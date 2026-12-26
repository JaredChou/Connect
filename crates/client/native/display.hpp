#pragma once
#include "common.hpp"
#ifdef CONNECT_QA
#include "display34.h"
#include "display41.h"
#endif

namespace video {
struct Screen {
    HWND window=nullptr;
    Ps pixel;
    Tex input,offline;
    Srv y,uv;
    Rtv dst;
    ComPtr<IDXGISwapChain1> chain;
    Params params;
    unsigned width=0,height=0;
    bool hdr=false,detail=false;
    void open(Gpu& gpu,const Format& f,HWND target){
        window=target;
        pixel=gpu.pixel(cs_display,sizeof(cs_display));
        auto pq=f.encoding==Hdr;
        DXGI_ADAPTER_DESC1 card{};
        detail=!pq && SUCCEEDED(gpu.adapter->GetDesc1(&card)) &&
            card.DedicatedVideoMemory>=(size_t(2)<<30) && !(card.Flags&DXGI_ADAPTER_FLAG_SOFTWARE);
        input=gpu.texture(f.width,f.height,frameFormat(pq),D3D11_BIND_SHADER_RESOURCE);
        y=gpu.srv(input.Get(),yFormat(pq));uv=gpu.srv(input.Get(),uvFormat(pq));
        params.mode[1]=pq?1.f:0.f;
        if(window) {
            DXGI_SWAP_CHAIN_DESC1 d{};
            d.Format=pq&&gpu.hdr?DXGI_FORMAT_R10G10B10A2_UNORM:DXGI_FORMAT_B8G8R8A8_UNORM;
            d.SampleDesc.Count=1;d.BufferUsage=DXGI_USAGE_RENDER_TARGET_OUTPUT;
            d.SwapEffect=DXGI_SWAP_EFFECT_FLIP_DISCARD;
            d.BufferCount=2;d.Scaling=DXGI_SCALING_STRETCH;d.AlphaMode=DXGI_ALPHA_MODE_IGNORE;
            d.Flags=DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
            RECT actual{};GetClientRect(window,&actual);
            d.Width=width=actual.right>0?UINT(actual.right):f.width;
            d.Height=height=actual.bottom>0?UINT(actual.bottom):f.height;
            CHECK(gpu.factory->CreateSwapChainForHwnd(gpu.device.Get(),window,&d,nullptr,nullptr,&chain));
            gpu.factory->MakeWindowAssociation(window,DXGI_MWA_NO_ALT_ENTER);
            ComPtr<IDXGISwapChain2> limited;
            if(SUCCEEDED(chain.As(&limited)))limited->SetMaximumFrameLatency(1);
            if(pq&&gpu.hdr){
                ComPtr<IDXGISwapChain3> swap3;
                UINT flags=0;
                auto space=DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                hdr=SUCCEEDED(chain.As(&swap3))&&SUCCEEDED(swap3->CheckColorSpaceSupport(space,&flags))&&
                    (flags&DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT)&&SUCCEEDED(swap3->SetColorSpace1(space));
            }
        }else{
            width=f.width;height=f.height;
            offline=gpu.texture(width,height,DXGI_FORMAT_B8G8R8A8_UNORM,D3D11_BIND_RENDER_TARGET);
            dst=gpu.rtv(offline.Get(),DXGI_FORMAT_B8G8R8A8_UNORM);
        }
        params.mode[3]=hdr?1.f:0.f;
    }
    void scale(const Format& f,UINT w,UINT h) {
        params.geo[0]=float(f.width);params.geo[1]=float(f.height);
        const float ratio=std::min(float(w)/f.width,float(h)/f.height);
        // A single display pass, SDR luma only. Keep the original sampler
        // on shared-memory adapters, very low resolutions and high fill rates.
        const bool eligible=detail && ratio<=2.f && std::min(f.width,f.height)>=720 &&
            uint64_t(w)*h*f.fps<=uint64_t(3840)*2160*60;
        params.mode[0]=eligible && ratio>1.f ? ratio : 0.f;
    }
    bool render(Gpu& gpu,const Format& f){
        if(window){
            if(IsIconic(window))return false;
            RECT r{};REQUIRE(GetClientRect(window,&r));
            if(r.right<=0 || r.bottom<=0)return false;
            if(width!=UINT(r.right)||height!=UINT(r.bottom)){
                dst.Reset();
                width=UINT(r.right);height=UINT(r.bottom);
                CHECK(chain->ResizeBuffers(0,width,height,DXGI_FORMAT_UNKNOWN,DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT));
            }
            if(!dst){
                Tex back;CHECK(chain->GetBuffer(0,IID_PPV_ARGS(&back)));
                CHECK(gpu.device->CreateRenderTargetView(back.Get(),nullptr,&dst));
            }
        }
        const float bg[4]={.004f,.006f,.008f,1};
        auto s=std::min(double(width)/f.width,double(height)/f.height);
        UINT w=std::max(1u,UINT(f.width*s+.5)),h=std::max(1u,UINT(f.height*s+.5));
        if(w!=width||h!=height)gpu.ctx->ClearRenderTargetView(dst.Get(),bg);
        scale(f,w,h);
        gpu.draw(dst.Get(),pixel.Get(),w,h,params,y.Get(),uv.Get(),(width-w)/2,(height-h)/2);
        if(window){
            auto hr=chain->Present(0,0);
            if(hr==DXGI_STATUS_OCCLUDED)return false;
            CHECK(hr);
        }
        return true;
    }
    void readback(Gpu& gpu,unsigned* out) {
        REQUIRE(offline);
        auto cpu=gpu.texture(width,height,DXGI_FORMAT_B8G8R8A8_UNORM,0,true);
        gpu.ctx->CopyResource(cpu.Get(),offline.Get());
        D3D11_MAPPED_SUBRESOURCE map{};
        CHECK(gpu.ctx->Map(cpu.Get(),0,D3D11_MAP_READ,0,&map));
        auto bytes=static_cast<const unsigned char*>(map.pData);
        unsigned lo=255,hi=0;
        for(UINT y1=5;y1<height;y1+=23)for(UINT x=5;x<width;x+=19){
            auto pixel1=bytes+size_t(y1)*map.RowPitch+x*4;
            unsigned l=(unsigned(pixel1[0])+pixel1[1]*2+pixel1[2])/4;
            lo=std::min(lo,l);hi=std::max(hi,l);
        }
        out[0]=lo;out[1]=hi;
        for(unsigned i=0;i<8;++i){
            auto px=bytes+(height*9/10)*size_t(map.RowPitch)+(width*(2*i+1)/16)*4;
            out[2+i]=(unsigned(px[0])+px[1]*2+px[2])/4;
        }
        gpu.ctx->Unmap(cpu.Get(),0);
    }
};

#ifdef CONNECT_QA
// Upload a synthetic NV12 target and compare both paths on the same GPU.
// No window or desktop source is created. Only aggregate error/time leaves.
extern "C" int cv_test_upscale(UINT width,UINT height,double* out,UINT capacity){
    PROTECT(([&](){
        constexpr UINT regions=7;
        REQUIRE(out&&capacity>=2*(regions+1)+6&&width<=3840&&height<=2160&&width*9==height*16&&width>=1280);
        Gpu gpu;gpu.init();
        Format f{1920,1080,60,9500,Hevc,1};
        Screen s;s.open(gpu,f,nullptr);
        auto old=gpu.pixel(cs_display41,sizeof(cs_display41));
        // Benchmark the candidate even on adapters disabled by the policy.
        s.detail=true;
        auto stage=gpu.texture(width,height,DXGI_FORMAT_B8G8R8A8_UNORM,0,true);
        auto target=gpu.texture(width,height,DXGI_FORMAT_B8G8R8A8_UNORM,D3D11_BIND_RENDER_TARGET);
        auto dst=gpu.rtv(target.Get(),DXGI_FORMAT_B8G8R8A8_UNORM);
        std::vector<BYTE> data(size_t(f.width)*f.height*3/2,128);
        auto signal=[](double x,double y,int region){
            if(region==0)return int(x/2)%2?224.:32.;
            if(region==1)return 128.+90.*sin(x*.8);
            if(region==3)return int(x)%2?224.:32.;
            if(region==4)return (int(x)%6==0||int(y)%9<2)?224.:32.;
            if(region==5)return 128.+32.*sin(x*.79+y*.15)+31.*sin(.05*x+1.2*y)+41.*cos(.72*x-.76*y);
            if(region==6)return 128.+std::clamp(750.*(sin(.27*x+.62*y)+.5*cos(.49*x-.21*y)),-102.,102.);
            return 32.+std::min(192.,x*.1);
        };
        for(UINT y=0;y<f.height;y++)for(UINT x=0;x<f.width;x++){
            double value=signal(x+.5,y+.5,regions*y/f.height);
            data[size_t(y)*f.width+x]=BYTE(16.5+value*219./255.);
        }
        gpu.ctx->UpdateSubresource(s.input.Get(),0,nullptr,data.data(),f.width,0);
        for(int path=0;path<2;path++){
            s.scale(f,width,height);
            auto draw=[&](){
                gpu.draw(dst.Get(),path?s.pixel.Get():old.Get(),width,height,s.params,s.y.Get(),s.uv.Get());
            };
            auto read=[&](){
                D3D11_MAPPED_SUBRESOURCE map{};
                gpu.ctx->CopyResource(stage.Get(),target.Get());
                CHECK(gpu.ctx->Map(stage.Get(),0,D3D11_MAP_READ,0,&map));
                return map;
            };
            draw();draw();read();gpu.ctx->Unmap(stage.Get(),0);
            LARGE_INTEGER freq{},begin{},end{};
            QueryPerformanceFrequency(&freq);QueryPerformanceCounter(&begin);
            constexpr int runs=24;
            for(int i=0;i<runs;i++)draw();
            auto map=read();QueryPerformanceCounter(&end);
            out[2*regions+path]=double(end.QuadPart-begin.QuadPart)*1e6/freq.QuadPart/runs;
            for(UINT region=0;region<regions;region++){
                double mse=0;
                constexpr UINT rows=12;
                for(UINT j=0;j<rows;j++){
                    const UINT y=height*(1+2*region)/(2*regions)+j;
                    auto row=static_cast<const BYTE*>(map.pData)+size_t(y)*map.RowPitch;
                    for(UINT x=4;x<width-4;x++){
                        double ref=0;
                        const int n=region==4?12:region>=5?4:1;
                        const int m=region>=5?4:12;
                        for(int iy=0;iy<n;iy++)for(int ix=0;ix<m;ix++)
                            ref+=signal((x+(ix+.5)/m)*f.width/width,(y+(iy+.5)/n)*f.height/height,region);
                        double delta=double(row[x*4+1])-ref/(n*m);
                        mse+=delta*delta;
                    }
                }
                out[2*region+path]=mse/((width-8)*rows);
            }
            gpu.ctx->Unmap(stage.Get(),0);
        }
        // Isolate chroma reconstruction on an actual NV12 plane. Measure
        // against area-integrated blue strokes, a gradient and a constant,
        // independent of either shader. Do not include readback in timings.
        const auto chroma=[](double x,UINT region) {
            if(region==0)return int(x/2)%2?171.:85.;
            if(region==1)return 128.+38.*sin(x*.23);
            return 128.;
        };
        std::fill(data.begin(),data.end(),BYTE(126));
        for(UINT y=0;y<540;y++)for(UINT x=0;x<960;x++){
            auto i=size_t(f.width)*f.height+y*f.width+x*2;
            data[i]=BYTE(chroma(x+.5,y/180)+.5);
            data[i+1]=128;
        }
        gpu.ctx->UpdateSubresource(s.input.Get(),0,nullptr,data.data(),f.width,0);
        for(int path=0;path<2;path++){
            gpu.draw(dst.Get(),path?s.pixel.Get():old.Get(),width,height,s.params,s.y.Get(),s.uv.Get());
            gpu.ctx->CopyResource(stage.Get(),target.Get());
            D3D11_MAPPED_SUBRESOURCE map{};
            CHECK(gpu.ctx->Map(stage.Get(),0,D3D11_MAP_READ,0,&map));
            for(UINT region=0;region<3;region++){
                const UINT row=height*(1+2*region)/6;
                const auto samples=static_cast<const BYTE*>(map.pData)+size_t(row)*map.RowPitch;
                double mse=0;
                for(UINT x=8;x<width-8;x++){
                    double u=0;
                    for(int j=0;j<24;j++)u+=chroma((x+(j+.5)/24.)*960/width,region);
                    const auto b=std::round(255.*(110./219.+1.8556*(u/24.-128.)/224.));
                    const auto delta=double(samples[x*4])-b;
                    mse+=delta*delta;
                }
                out[2*(regions+1)+2*region+path]=mse/(width-16);
            }
            gpu.ctx->Unmap(stage.Get(),0);
        }
    })())
}
#endif

struct Decoder {
    Gpu gpu;
    Screen screen;
    Codec codec;
    AvFrame image;
    Packet packet;
    Format fmt{};
    unsigned sequence=0,outCount=0;
    bool hardware=false,haveFrame=false;
    std::vector<BYTE> upload;
    static AVPixelFormat choose(AVCodecContext* c,const AVPixelFormat* choices) {
        const auto fmt=static_cast<Decoder*>(c->opaque);
        const auto software=fmt->fmt.encoding==Hdr?AV_PIX_FMT_YUV420P10LE:AV_PIX_FMT_YUV420P;
        for(auto p=choices;*p!=AV_PIX_FMT_NONE;++p){
            if(c->hw_device_ctx && *p==AV_PIX_FMT_D3D11)return *p;
        }
        for(auto p=choices;*p!=AV_PIX_FMT_NONE;++p){
            if(*p==software || *p==AV_PIX_FMT_NV12 || *p==AV_PIX_FMT_P010LE)return *p;
        }
        return AV_PIX_FMT_NONE;
    }
    void init(const Format& f,HWND window,unsigned sw) {
        fmt=f;
        REQUIRE(f.width<=3840&&f.height<=3840&&std::min(f.width,f.height)<=2160&&f.width>=240&&f.height>=144&&!(f.width&1)&&!(f.height&1)&&f.encoding<=Hdr);
        gpu.init(window);
        screen.open(gpu,fmt,window);
        auto decoder=avcodec_find_decoder(f.encoding==Avc?AV_CODEC_ID_H264:AV_CODEC_ID_HEVC);REQUIRE(decoder);
        codec.raw=avcodec_alloc_context3(decoder);REQUIRE(codec.raw);
        codec->max_pixels=int64_t((f.width+127)&~127u)*((f.height+127)&~127u);
        codec->flags|=AV_CODEC_FLAG_LOW_DELAY;
        codec->thread_count=sw?int(std::clamp(sw,1u,6u)):1;codec->thread_type=FF_THREAD_SLICE;
        codec->get_format=choose;codec->opaque=this;
        if(!sw)codec->hw_device_ctx=av_buffer_ref(gpu.avdev);
        CHECK(avcodec_open2(codec,decoder,nullptr));
        image.raw=av_frame_alloc();packet.raw=av_packet_alloc();REQUIRE(image.raw&&packet.raw);
    }
    void copy_cpu(){
        const auto w=fmt.width,h=fmt.height;
        const bool ten=fmt.encoding==Hdr;
        const UINT pitch=w*(ten?2:1);
        const auto size=size_t(pitch)*h;
        const auto format=image->format;
        REQUIRE((ten && (format==AV_PIX_FMT_YUV420P10LE||format==AV_PIX_FMT_P010LE)) ||
             (!ten && (format==AV_PIX_FMT_YUV420P||format==AV_PIX_FMT_NV12)));
        upload.resize(size*3/2);
        for(UINT y1=0;y1<h;++y1){
            auto src=image->data[0]+ptrdiff_t(y1)*image->linesize[0];
            auto dst=upload.data()+size_t(y1)*pitch;
            if(format==AV_PIX_FMT_YUV420P10LE){
                for(UINT i=0;i<w;++i)reinterpret_cast<uint16_t*>(dst)[i]=uint16_t(reinterpret_cast<uint16_t*>(src)[i]<<6);
            }else memcpy(dst,src,pitch);
        }
        for(UINT y1=0;y1<h/2;++y1){
            auto u=image->data[1]+ptrdiff_t(y1)*image->linesize[1];
            auto dest=upload.data()+size+size_t(y1)*pitch;
            if(format==AV_PIX_FMT_P010LE||format==AV_PIX_FMT_NV12){memcpy(dest,u,pitch);continue;}
            auto v=image->data[2]+ptrdiff_t(y1)*image->linesize[2];
            if(ten){
                auto values=reinterpret_cast<uint16_t*>(dest);
                for(UINT i=0;i<w/2;++i){
                    values[2*i]=uint16_t(reinterpret_cast<uint16_t*>(u)[i]<<6);
                    values[2*i+1]=uint16_t(reinterpret_cast<uint16_t*>(v)[i]<<6);
                }
            }else{
                for(UINT i=0;i<w/2;++i){dest[2*i]=u[i];dest[2*i+1]=v[i];}
            }
        }
        gpu.ctx->UpdateSubresource(screen.input.Get(),0,nullptr,upload.data(),pitch,0);
    }
    unsigned submit(const BYTE* bytes,unsigned len){
        REQUIRE(len&&len<=4*1024*1024);
        av_packet_unref(packet);CHECK(av_new_packet(packet,int(len)));
        memcpy(packet->data,bytes,len);
        packet->pts=packet->dts=sequence++;
        CHECK(avcodec_send_packet(codec,packet));
        bool output=false;
        for(int i=0;i<4;++i){
            av_frame_unref(image);
            int result=avcodec_receive_frame(codec,image);
            if(result==AVERROR(EAGAIN))break;
            CHECK(result);
            REQUIRE(image->width==int(fmt.width)&&image->height==int(fmt.height));
            hardware=image->format==AV_PIX_FMT_D3D11;
            if(hardware){
                auto tex=reinterpret_cast<ID3D11Texture2D*>(image->data[0]);REQUIRE(tex);
                D3D11_TEXTURE2D_DESC d{};tex->GetDesc(&d);
                REQUIRE(d.Format==frameFormat(fmt.encoding==Hdr)&&d.Width>=fmt.width&&d.Height>=fmt.height);
                D3D11_BOX crop{0,0,0,fmt.width,fmt.height,1};
                gpu.ctx->CopySubresourceRegion(screen.input.Get(),0,0,0,0,tex,UINT(uintptr_t(image->data[1])),&crop);
            }else {
                screen.detail=false;
                copy_cpu();
            }
            output=true;haveFrame=true;++outCount;
        }
        if(!output)return 0;
        bool shown=screen.render(gpu,fmt);
        return unsigned(shown)|unsigned(hardware)*2u|unsigned(screen.hdr)*4u|8u;
    }
};
}
