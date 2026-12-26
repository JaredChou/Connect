#pragma once
#include "common.hpp"

namespace video {
// Small cursor overlay. The desktop remains on the GPU throughout capture.
struct Pointer {
    HCURSOR shape=nullptr;
    UINT width=0,height=0,hotX=0,hotY=0;
    bool separate=false;
    Srv view;
    void refresh(Gpu& gpu,Params& params,bool always){
        params.cursor[2]=params.cursor[3]=0;
        CURSORINFO info{};info.cbSize=sizeof(info);
        if((!separate&&!always)||!GetCursorInfo(&info)||!(info.flags&CURSOR_SHOWING))return;
        if(info.hCursor!=shape){
            ICONINFO meta{};
            if(!GetIconInfo(info.hCursor,&meta))return;
            hotX=meta.xHotspot;hotY=meta.yHotspot;
            BITMAP bitmap{};
            GetObjectW(meta.hbmColor?meta.hbmColor:meta.hbmMask,sizeof(bitmap),&bitmap);
            width=std::clamp<LONG>(bitmap.bmWidth,1,256);
            height=std::clamp<LONG>(meta.hbmColor?bitmap.bmHeight:bitmap.bmHeight/2,1,256);
            if(meta.hbmColor)DeleteObject(meta.hbmColor);
            if(meta.hbmMask)DeleteObject(meta.hbmMask);
            BITMAPINFO bi{};
            bi.bmiHeader.biSize=sizeof(BITMAPINFOHEADER);bi.bmiHeader.biWidth=width;
            bi.bmiHeader.biHeight=-int(height); bi.bmiHeader.biPlanes=1;bi.bmiHeader.biBitCount=32;
            HDC dc=CreateCompatibleDC(nullptr);if(!dc)return;
            void* bits=nullptr;HBITMAP bmp=CreateDIBSection(dc,&bi,DIB_RGB_COLORS,&bits,nullptr,0);
            if(!bmp){DeleteDC(dc);return;}
            auto old=SelectObject(dc,bmp);
            const auto size=width*height*4;
            std::vector<uint8_t> pixels(size);
            // White/black composition also handles old monochrome cursor masks.
            memset(bits,0,size);DrawIconEx(dc,0,0,info.hCursor,width,height,0,nullptr,DI_NORMAL);
            GdiFlush();memcpy(pixels.data(),bits,size);
            memset(bits,255,size);DrawIconEx(dc,0,0,info.hCursor,width,height,0,nullptr,DI_NORMAL);GdiFlush();
            auto white=static_cast<uint8_t*>(bits);
            for(unsigned i=0;i<size;i+=4)pixels[i+3]=uint8_t(255-std::clamp(int(white[i])-pixels[i],0,255));
            SelectObject(dc,old);DeleteObject(bmp);DeleteDC(dc);
            auto tex=gpu.texture(width,height,DXGI_FORMAT_B8G8R8A8_UNORM,D3D11_BIND_SHADER_RESOURCE);
            gpu.ctx->UpdateSubresource(tex.Get(),0,nullptr,pixels.data(),width*4,0);
            view=gpu.srv(tex.Get(),DXGI_FORMAT_B8G8R8A8_UNORM);shape=info.hCursor;
        }
        params.cursor[0]=float(info.ptScreenPos.x-gpu.screen.DesktopCoordinates.left-int(hotX));
        params.cursor[1]=float(info.ptScreenPos.y-gpu.screen.DesktopCoordinates.top-int(hotY));
        params.cursor[2]=float(width);params.cursor[3]=float(height);
    }
};

struct Source {
    ComPtr<IDXGIOutputDuplication> dup;
    Tex snapshot;
    Srv input;
    Rtv target;
    Ps bars,luma,chroma;
    Params params;
    Pointer mouse;
    bool test=false,linear=false,got=false,holding=false;
    unsigned desktopCount=0,realFmt=0;
    unsigned sw=0,sh=0,count=0;
    UINT turns=0;
    bool sideways()const{return (turns&1)!=0;}
    UINT visibleWidth()const{return sideways()?sh:sw;}
    UINT visibleHeight()const{return sideways()?sw:sh;}
    Rtv cachedY,cachedUV;
    ID3D11Texture2D *cached=nullptr;
    UINT cachedIndex=0;
    // DXGI can accumulate overlapping updates while we own the frame.
    // Release immediately before acquiring the next one, including the
    // initial desktop image, and release any final frame on teardown.
    ~Source(){if(holding)dup->ReleaseFrame();}
    HRESULT next(UINT wait,DXGI_OUTDUPL_FRAME_INFO& info,IDXGIResource** resource) {
        if(holding){
            holding=false;
            CHECK(dup->ReleaseFrame());
        }
        auto hr=dup->AcquireNextFrame(wait,&info,resource);
        holding=SUCCEEDED(hr);
        return hr;
    }
    void init(Gpu& gpu,Format& f,unsigned source) {
        test=source!=0;
        linear=test?source==2:gpu.hdr;
        REQUIRE(f.encoding!=Hdr||linear);
        DXGI_FORMAT fmt=linear?DXGI_FORMAT_R16G16B16A16_FLOAT:DXGI_FORMAT_B8G8R8A8_UNORM;
        if(test){
            turns=source>=3&&source<=5?source-2:0;
            if(source>=6)params.geo[3]=6.f;
            sw=sideways()?f.height:f.width;sh=sideways()?f.width:f.height;
        }
        else {
            ComPtr<IDXGIOutput5> out5;
            HRESULT hr=E_NOINTERFACE;
            // A Windows Advanced Color SDR desktop can be composed in linear
            // scRGB too. The legacy 8-bit duplication path can quantize that
            // linear surface before the SDR transfer function is applied.
            if(SUCCEEDED(gpu.output.As(&out5))){
                const DXGI_FORMAT formats[] = {
                    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM
                };
                hr=out5->DuplicateOutput1(gpu.device.Get(),0,linear?1u:2u,formats,&dup);
            }
            if(FAILED(hr)){
                if(linear || hr!=E_NOINTERFACE){CHECK(hr);}
                CHECK(gpu.output->DuplicateOutput(gpu.device.Get(),&dup));
            }
            DXGI_OUTDUPL_DESC desc{};dup->GetDesc(&desc);
            if(desc.Rotation>=DXGI_MODE_ROTATION_ROTATE90&&desc.Rotation<=DXGI_MODE_ROTATION_ROTATE270)
                turns=UINT(desc.Rotation)-UINT(DXGI_MODE_ROTATION_IDENTITY);
            params.mode[2]=gpu.paperWhite();
            // DuplicateOutput1 may report DXGI_FORMAT_UNKNOWN until a real
            // surface arrives. Use the actual resource for size and format.
            DXGI_OUTDUPL_FRAME_INFO first{}; ComPtr<IDXGIResource> res;
            CHECK(next(1200,first,res.GetAddressOf()));
            Tex tex;CHECK(res.As(&tex));D3D11_TEXTURE2D_DESC d{};tex->GetDesc(&d);
            sw=d.Width;sh=d.Height;fmt=d.Format;
            linear=fmt==DXGI_FORMAT_R16G16B16A16_FLOAT;
            REQUIRE(linear||fmt==DXGI_FORMAT_B8G8R8A8_UNORM||fmt==DXGI_FORMAT_R8G8B8A8_UNORM||fmt==DXGI_FORMAT_R10G10B10A2_UNORM);
            REQUIRE(f.encoding!=Hdr||linear);
            if(linear&&!gpu.hdr)params.mode[2]=1.f;
            snapshot=gpu.texture(sw,sh,fmt,D3D11_BIND_SHADER_RESOURCE|D3D11_BIND_RENDER_TARGET);
            gpu.ctx->CopyResource(snapshot.Get(),tex.Get());
            mouse.separate=!!first.PointerPosition.Visible;got=true;
            double scale=std::min({1.,double(f.width)/visibleWidth(),double(f.height)/visibleHeight()});
            f.width=UINT(visibleWidth()*scale+0.5)&~1u;f.height=UINT(visibleHeight()*scale+0.5)&~1u;
        }
        REQUIRE(f.width>=240&&f.height>=144&&sw&&sh);
        if(test)snapshot=gpu.texture(sw,sh,fmt,D3D11_BIND_SHADER_RESOURCE|D3D11_BIND_RENDER_TARGET);
        input=gpu.srv(snapshot.Get(),fmt);
        if(test){target=gpu.rtv(snapshot.Get(),fmt);bars=gpu.pixel(cs_bars,sizeof(cs_bars));}
        params.geo[0]=float(visibleWidth());params.geo[1]=float(visibleHeight());params.geo[2]=float(turns);
        params.mode[0]=linear?(test||gpu.hdr?1.f:2.f):0.f;params.mode[1]=f.encoding==Hdr?1.f:0.f;
        luma=gpu.pixel(cs_luma,sizeof(cs_luma));chroma=gpu.pixel(cs_chroma,sizeof(cs_chroma));
    }
    bool acquire(Gpu& gpu,bool repeat,UINT waitMs) {
        if(test){
            params.mode[3]=float(count++%120)/120.f;
            gpu.draw(target.Get(),bars.Get(),sw,sh,params);
            return true;
        }
        DXGI_OUTDUPL_FRAME_INFO info{};ComPtr<IDXGIResource> resource;
        auto hr=next(waitMs,info,resource.GetAddressOf());
        if(hr==DXGI_ERROR_WAIT_TIMEOUT)return got&&repeat;
        CHECK(hr);
        if(info.LastMouseUpdateTime.QuadPart)mouse.separate=!!info.PointerPosition.Visible;
        if(info.LastPresentTime.QuadPart||!got){
            Tex tex;CHECK(resource.As(&tex));
            D3D11_TEXTURE2D_DESC d{};tex->GetDesc(&d);
            REQUIRE(d.Width==sw&&d.Height==sh);
            realFmt=d.Format; desktopCount++;
            D3D11_TEXTURE2D_DESC stored{};snapshot->GetDesc(&stored);
            if(d.Format!=stored.Format) {
                REQUIRE(params.mode[1]<.5f && (d.Format==DXGI_FORMAT_B8G8R8A8_UNORM || d.Format==DXGI_FORMAT_R16G16B16A16_FLOAT));
                linear=d.Format==DXGI_FORMAT_R16G16B16A16_FLOAT;
                params.mode[0]=linear?(gpu.hdr?1.f:2.f):0.f;
                params.mode[2]=gpu.paperWhite();
                snapshot=gpu.texture(sw,sh,d.Format,D3D11_BIND_SHADER_RESOURCE|D3D11_BIND_RENDER_TARGET);
                input=gpu.srv(snapshot.Get(),d.Format);
            }
            gpu.ctx->CopyResource(snapshot.Get(),tex.Get());
            got=true;
        }
        return got;
    }
    void convert(Gpu& gpu,const Format& f,ID3D11Texture2D* tex,UINT index){
        if(!test)mouse.refresh(gpu,params,false);
        bool hdr=f.encoding==Hdr;
        if(tex!=cached||index!=cachedIndex){
            cachedY=gpu.rtv(tex,yFormat(hdr),index);
            cachedUV=gpu.rtv(tex,uvFormat(hdr),index);
            cached=tex;cachedIndex=index;
        }
        gpu.draw(cachedY.Get(),luma.Get(),f.width,f.height,params,input.Get(),mouse.view.Get());
        gpu.draw(cachedUV.Get(),chroma.Get(),f.width/2,f.height/2,params,input.Get(),mouse.view.Get());
    }
};
}
