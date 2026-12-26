#pragma once
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <mmsystem.h>
#include <wrl/client.h>
#include <d3d11_1.h>
#include <d3d10.h>
#include <dxgi1_6.h>
#include <algorithm>
#include <array>
#include <cstdint>
#include <memory>
#include <string>
#include <vector>
#include <cmath>
#include <cstring>
#include <cstdio>
#include <mutex>
extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_d3d11va.h>
#include <libavutil/opt.h>
#include <libavutil/imgutils.h>
#include <libavutil/pixdesc.h>
}
#include "vs.h"
#include "luma.h"
#include "chroma.h"
#include "display.h"
#include "bars.h"

namespace video {
using Microsoft::WRL::ComPtr;
using Tex=ComPtr<ID3D11Texture2D>;
using Srv=ComPtr<ID3D11ShaderResourceView>;
using Rtv=ComPtr<ID3D11RenderTargetView>;
using Ps=ComPtr<ID3D11PixelShader>;
struct Error { int code; unsigned line; const char* file; };
inline thread_local Error last{};
#define CHECK(call) do{int status_=static_cast<int>(call); if(status_<0) throw Error{status_, __LINE__, __FILE__};}while(0)
#define REQUIRE(x) do{if(!(x)) throw Error{static_cast<int>(E_INVALIDARG),__LINE__,__FILE__};}while(0)
#define PROTECT(action) try {action;return 0;}catch(const Error& e){ last=e;return e.code;}catch(...){last={static_cast<int>(E_FAIL),__LINE__,__FILE__};return static_cast<int>(E_FAIL);}

struct Apartment {
    bool com=false, timer=false;
    Apartment(){
        auto hr=CoInitializeEx(nullptr,COINIT_MULTITHREADED);
        com=SUCCEEDED(hr);if(hr!=RPC_E_CHANGED_MODE){CHECK(hr);}
        timer=timeBeginPeriod(1)==TIMERR_NOERROR;
        static std::once_flag init;
        std::call_once(init,[]{av_log_set_level(AV_LOG_QUIET);});
    }
    ~Apartment(){if(timer)timeEndPeriod(1);if(com)CoUninitialize();}
};
#define AV_GUARD(type,fn,name) struct name { type* raw=nullptr; \
    name()=default;name(const name&)=delete;name& operator=(const name&)=delete; \
    type* operator->()const{return raw;} operator type*()const{return raw;} \
    ~name(){fn(&raw);} void reset(){fn(&raw);} }
AV_GUARD(AVBufferRef,av_buffer_unref,Buffer);
AV_GUARD(AVFrame,av_frame_free,AvFrame);
AV_GUARD(AVCodecContext,avcodec_free_context,Codec);
AV_GUARD(AVPacket,av_packet_free,Packet);

enum Engine : unsigned { Auto=0, Amd=1,Nvidia=2,Intel=3,OpenH264=4,IntelCopy=6 };
enum Encoding : unsigned { Avc=0,Hevc=1,Hdr=2 };
struct Format {
    unsigned width,height,fps,kbps,encoding,engine;
};
struct Frame {
    const BYTE* ptr;
    unsigned length,sequence,key,bytes,waited;
};
static_assert(sizeof(Frame)==32 && sizeof(Format)==24);
struct Params {
    float mode[4]{0,0,2.5f,0};
    float geo[4]{0,0,1,1}; // capture rotation or display texture UV scaling
    float cursor[4]{};
};
struct Gpu {
    Apartment apartment;
    ComPtr<IDXGIFactory2> factory;
    ComPtr<IDXGIAdapter1> adapter;
    ComPtr<IDXGIOutput1> output;
    ComPtr<ID3D11Device> device;
    ComPtr<ID3D11DeviceContext> ctx;
    ComPtr<ID3D11VertexShader> vertex;
    ComPtr<ID3D11SamplerState> sampler;
    ComPtr<ID3D11Buffer> params;
    DXGI_OUTPUT_DESC screen{};
    unsigned vendor=0;
    Buffer avdev;
    bool hdr=false;
    float paperWhite() const{
        if(!hdr)return 1.f;
        UINT n=0,m=0;
        if(GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS,&n,&m)!=ERROR_SUCCESS||!n||n>128||m>512)return 2.5f;
        std::vector<DISPLAYCONFIG_PATH_INFO> path(n);
        std::vector<DISPLAYCONFIG_MODE_INFO> modes(m);
        if(QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS,&n,path.data(),&m,modes.data(),nullptr)!=ERROR_SUCCESS)return 2.5f;
        for(UINT i=0;i<n;++i){
            DISPLAYCONFIG_SOURCE_DEVICE_NAME name{};
            const auto &src=path[i].sourceInfo;const auto &dst=path[i].targetInfo;
            name.header={DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,sizeof(name),src.adapterId,src.id};
            if(DisplayConfigGetDeviceInfo(&name.header)!=ERROR_SUCCESS||_wcsicmp(name.viewGdiDeviceName,screen.DeviceName)!=0)continue;
            DISPLAYCONFIG_SDR_WHITE_LEVEL white{};
            white.header={DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,sizeof(white),dst.adapterId,dst.id};
            if(DisplayConfigGetDeviceInfo(&white.header)==ERROR_SUCCESS&&white.SDRWhiteLevel>0)
                return std::clamp(float(white.SDRWhiteLevel)/1000.f,1.f,12.5f);
        }
        return 2.5f;
    }
    void init(HWND window=nullptr,bool probe=false){
        CHECK(CreateDXGIFactory1(IID_PPV_ARGS(&factory)));
        const auto monitor=window?MonitorFromWindow(window,MONITOR_DEFAULTTOPRIMARY):MonitorFromPoint({0,0},MONITOR_DEFAULTTOPRIMARY);
        for(UINT i=0;!output && i<32;++i){
            ComPtr<IDXGIAdapter1> card;if(FAILED(factory->EnumAdapters1(i,&card)))break;
            for(UINT j=0;j<32;++j){
                ComPtr<IDXGIOutput> port;if(FAILED(card->EnumOutputs(j,&port)))break;
                DXGI_OUTPUT_DESC d{};
                if(SUCCEEDED(port->GetDesc(&d)) && d.AttachedToDesktop && d.Monitor==monitor && SUCCEEDED(port.As(&output))){
                    screen=d;adapter=card;break;
                }
            }
        }
        REQUIRE(output);
        DXGI_ADAPTER_DESC1 desc{};CHECK(adapter->GetDesc1(&desc));vendor=desc.VendorId;
        ComPtr<IDXGIOutput6> advanced;DXGI_OUTPUT_DESC1 d1{};
        hdr=SUCCEEDED(output.As(&advanced))&&SUCCEEDED(advanced->GetDesc1(&d1))&&d1.ColorSpace==DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        auto flags=D3D11_CREATE_DEVICE_BGRA_SUPPORT|D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        CHECK(D3D11CreateDevice(adapter.Get(),D3D_DRIVER_TYPE_UNKNOWN,nullptr,flags,nullptr,0,D3D11_SDK_VERSION,&device,nullptr,&ctx));
        if(probe)return;
        ComPtr<ID3D10Multithread> threads;
        if(SUCCEEDED(device.As(&threads)))threads->SetMultithreadProtected(TRUE);
        avdev.raw=av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA);REQUIRE(avdev.raw);
        auto hw=static_cast<AVD3D11VADeviceContext*>(reinterpret_cast<AVHWDeviceContext*>(avdev->data)->hwctx);
        device->AddRef();hw->device=device.Get();
        CHECK(av_hwdevice_ctx_init(avdev));
        CHECK(device->CreateVertexShader(cs_vs,sizeof(cs_vs),nullptr,&vertex));
        D3D11_SAMPLER_DESC s{};s.Filter=D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT;
        s.AddressU=s.AddressV=s.AddressW=D3D11_TEXTURE_ADDRESS_CLAMP;
        s.MaxLOD=D3D11_FLOAT32_MAX;
        CHECK(device->CreateSamplerState(&s,&sampler));
        D3D11_BUFFER_DESC b{};b.Usage=D3D11_USAGE_DEFAULT;b.BindFlags=D3D11_BIND_CONSTANT_BUFFER;b.ByteWidth=sizeof(Params);
        CHECK(device->CreateBuffer(&b,nullptr,&params));
    }
    bool canDecode(const GUID& profile,DXGI_FORMAT fmt){
        ComPtr<ID3D11VideoDevice> v; BOOL ok=FALSE;
        return SUCCEEDED(device.As(&v))&&SUCCEEDED(v->CheckVideoDecoderFormat(&profile,fmt,&ok))&&ok;
    }
    Tex texture(UINT w,UINT h,DXGI_FORMAT fmt,UINT flags,bool stage=false){
        D3D11_TEXTURE2D_DESC d{};
        d.Width=w;d.Height=h;d.Format=fmt;d.MipLevels=1;
        d.ArraySize=1;d.SampleDesc.Count=1;
        d.Usage=stage?D3D11_USAGE_STAGING:D3D11_USAGE_DEFAULT;
        d.BindFlags=flags;d.CPUAccessFlags=stage?D3D11_CPU_ACCESS_READ:0;
        Tex t; CHECK(device->CreateTexture2D(&d,nullptr,&t));return t;
    }
    Ps pixel(const BYTE* bytes,size_t len){
        Ps p;CHECK(device->CreatePixelShader(bytes,len,nullptr,&p));return p;
    }
    Srv srv(ID3D11Texture2D* t,DXGI_FORMAT fmt){
        D3D11_SHADER_RESOURCE_VIEW_DESC v{};v.Format=fmt;
        v.ViewDimension=D3D11_SRV_DIMENSION_TEXTURE2D;v.Texture2D.MipLevels=1;
        Srv r;CHECK(device->CreateShaderResourceView(t,&v,&r));return r;
    }
    Rtv rtv(ID3D11Texture2D* t,DXGI_FORMAT fmt,UINT index=0) {
        D3D11_TEXTURE2D_DESC d{};t->GetDesc(&d);
        D3D11_RENDER_TARGET_VIEW_DESC v{};v.Format=fmt;
        if(d.ArraySize==1)v.ViewDimension=D3D11_RTV_DIMENSION_TEXTURE2D;
        else {
            v.ViewDimension=D3D11_RTV_DIMENSION_TEXTURE2DARRAY;
            v.Texture2DArray.ArraySize=1;v.Texture2DArray.FirstArraySlice=index;
        }
        Rtv r;CHECK(device->CreateRenderTargetView(t,&v,&r));return r;
    }
    void draw(ID3D11RenderTargetView* target,ID3D11PixelShader* shader,UINT w,UINT h,const Params& constants,
              ID3D11ShaderResourceView* image=nullptr,ID3D11ShaderResourceView* extra=nullptr,UINT x=0,UINT y=0) {
        ctx->UpdateSubresource(params.Get(),0,nullptr,&constants,0,0);
        D3D11_VIEWPORT viewport{float(x),float(y),float(w),float(h),0,1};
        ctx->RSSetViewports(1,&viewport);
        ctx->IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        ctx->VSSetShader(vertex.Get(),nullptr,0);ctx->PSSetShader(shader,nullptr,0);
        ctx->PSSetSamplers(0,1,sampler.GetAddressOf());
        ctx->PSSetConstantBuffers(0,1,params.GetAddressOf());
        ID3D11ShaderResourceView* textures[2]={image,extra};
        ctx->PSSetShaderResources(0,2,textures);
        ctx->OMSetRenderTargets(1,&target,nullptr);
        ctx->Draw(3,0);
        ctx->OMSetRenderTargets(0,nullptr,nullptr);
        ID3D11ShaderResourceView* clear[2]{};ctx->PSSetShaderResources(0,2,clear);
    }
};
inline DXGI_FORMAT yFormat(bool hdr){return hdr?DXGI_FORMAT_R16_UNORM:DXGI_FORMAT_R8_UNORM;}
inline DXGI_FORMAT uvFormat(bool hdr){return hdr?DXGI_FORMAT_R16G16_UNORM:DXGI_FORMAT_R8G8_UNORM;}
inline DXGI_FORMAT frameFormat(bool hdr){return hdr?DXGI_FORMAT_P010:DXGI_FORMAT_NV12;}
}
