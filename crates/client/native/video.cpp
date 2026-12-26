#include "encode.hpp"
#include "display.hpp"
using namespace video;
extern "C" {
#ifdef CONNECT_QA
int cv_test_still(Encoder* e) {
    PROTECT(
        REQUIRE(e && e->source.test && e->source.params.geo[3]==6.f);
        e->source.count=0;
    )
}
// Compare generated content only. A desktop source or onscreen decoder is
// never accepted by the readback test.
int cv_test_quality(Encoder* e,Decoder* d,double* mse,unsigned count) {
    PROTECT(([&](){
        REQUIRE(e && d && mse && e->source.test && e->source.params.geo[3]==6.f);
        REQUIRE(!d->screen.window && d->screen.offline && d->haveFrame);
        const auto w=e->source.sw,h=e->source.sh;
        REQUIRE(w==d->screen.width && h==d->screen.height && !e->source.linear && (count==2 || count==4));
        struct Sample {
            Gpu& gpu; Tex staging;
            D3D11_MAPPED_SUBRESOURCE mapped{};
            Sample(Gpu& g,ID3D11Texture2D* surface,UINT w,UINT h):gpu(g){
                staging=gpu.texture(w,h,DXGI_FORMAT_B8G8R8A8_UNORM,0,true);
                gpu.ctx->CopyResource(staging.Get(),surface);
                CHECK(gpu.ctx->Map(staging.Get(),0,D3D11_MAP_READ,0,&mapped));
            }
            ~Sample(){gpu.ctx->Unmap(staging.Get(),0);}
            int get(UINT x,UINT y)const{
                return static_cast<const BYTE*>(mapped.pData)[size_t(y)*mapped.RowPitch+x*4+1];
            }
        };
        Sample a(e->gpu,e->source.snapshot.Get(),w,h);
        if(count==4) {
            // Exactly 1080p to 1440p. Each destination pixel covers three
            // quarters of a source pixel per axis. Integrate its footprint
            // in integer quarters, without using either filter as a reference.
            REQUIRE(w==1920 && h==1080 && d->hardware);
            constexpr UINT ow=2560,oh=1440;
            auto& gpu=d->gpu;
            auto& s=d->screen;
            auto target=gpu.texture(ow,oh,DXGI_FORMAT_B8G8R8A8_UNORM,D3D11_BIND_RENDER_TARGET);
            auto dst=gpu.rtv(target.Get(),DXGI_FORMAT_B8G8R8A8_UNORM);
            auto old=gpu.pixel(cs_display41,sizeof(cs_display41));
            auto params=s.params;
            params.mode[0]=float(ow)/w;
            for(int path=0;path<2;path++) {
                gpu.draw(dst.Get(),path?s.pixel.Get():old.Get(),ow,oh,params,s.y.Get(),s.uv.Get());
                Sample b(gpu,target.Get(),ow,oh);
                uint64_t sums[2]{},counts[2]{};
                for(UINT y=3;y<oh-3;y+=5) {
                    int i=y*100>=oh*23;
                    UINT sy=3*y/4;
                    int fy=std::max(0,int(3*y%4)-1);
                    for(UINT x=3;x<ow-3;x+=5) {
                        UINT sx=3*x/4;
                        int fx=std::max(0,int(3*x%4)-1);
                        int t=(3-fx)*a.get(sx,sy)+fx*a.get(sx+1,sy);
                        int u=(3-fx)*a.get(sx,sy+1)+fx*a.get(sx+1,sy+1);
                        int diff=(3-fy)*t+fy*u-9*b.get(x,y);
                        sums[i]+=diff*diff;
                        ++counts[i];
                    }
                }
                for(int i=0;i<2;i++)mse[2*i+path]=double(sums[i])/(81.*counts[i]);
            }
            return;
        }
        Sample b(d->gpu,d->screen.offline.Get(),w,h);
        uint64_t sums[2]{}, counts[2]{};
        for(UINT y=1;y<h;y+=5){
            auto i=unsigned(y*100>=h*23);
            for(UINT x=1;x<w;x+=5){
                int diff=a.get(x,y)-b.get(x,y);
                sums[i]+=diff*diff;++counts[i];
            }
        }
        for(int i=0;i<2;i++)mse[i]=double(sums[i])/counts[i];
    })())
}
// Opt-in local regression test. Only read a single pixel of our own test tile.
struct TileSession { Gpu gpu; Source src; };
int cv_test_tile(HWND tile, unsigned* color, TileSession** handle) {
    PROTECT(
        if(!tile){delete *handle; *handle=nullptr; return 0;}
        RECT rect{};
        REQUIRE(GetWindowRect(tile,&rect) && rect.left==32 && rect.top==32 &&
                rect.right==128 && rect.bottom==128 && IsWindowVisible(tile));
        if(!*handle){
            auto probe=std::make_unique<TileSession>();
            probe->gpu.init(nullptr,true);
            Format fmt{};fmt.width=1920;fmt.height=1080;
            probe->src.init(probe->gpu,fmt,0);
            *handle=probe.release();
        }
        auto& gpu=(*handle)->gpu;
        auto& src=(*handle)->src;
        src.acquire(gpu,true,40);
        REQUIRE(!src.turns);
        D3D11_TEXTURE2D_DESC d{};src.snapshot->GetDesc(&d);
        auto single=gpu.texture(1,1,d.Format,0,true);
        D3D11_BOX box{};box.top=box.left=80;box.bottom=box.right=81;box.back=1;
        gpu.ctx->CopySubresourceRegion(single.Get(),0,0,0,0,src.snapshot.Get(),0,&box);
        D3D11_MAPPED_SUBRESOURCE m{};
        CHECK(gpu.ctx->Map(single.Get(),0,D3D11_MAP_READ,0,&m));
        const auto b=static_cast<const BYTE*>(m.pData);
        const auto h=static_cast<const unsigned short*>(m.pData);
        *color=src.linear ? (h[1]>0x3400 && h[0]<0x3000 ? 1 : h[0]>0x3400 && h[1]<0x3000 ? 2 : 0)
            : (b[1]>140 && b[0]<90 ? 1 : b[0]>140 && b[1]<90 ? 2 : 0);
        gpu.ctx->Unmap(single.Get(),0);
    )
}
#endif
unsigned cv_error_line(){return last.line;}
int cv_decoder(Decoder** ptr,const Format* f,HWND window,unsigned software){
    PROTECT(auto d=std::make_unique<Decoder>(); d->init(*f,window,software);*ptr=d.release())
}
void cv_decoder_free(Decoder* p){delete p;}
int cv_decode(Decoder* p,const BYTE* data,unsigned size,unsigned* flags){PROTECT(*flags=p->submit(data,size))}
int cv_readback(Decoder* p,unsigned* out){PROTECT(p->screen.readback(p->gpu,out))}
int cv_redraw(Decoder* p){PROTECT(if(p->haveFrame)p->screen.render(p->gpu,p->fmt))}
unsigned cv_capabilities(){
    try{
        Gpu gpu;gpu.init(nullptr,true);
        return (gpu.hdr?1u:0u)|
            (gpu.canDecode(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,DXGI_FORMAT_NV12)?2u:0u)|
            (gpu.canDecode(D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10,DXGI_FORMAT_P010)?4u:0u)|
            (gpu.canDecode(D3D11_DECODER_PROFILE_H264_VLD_NOFGT,DXGI_FORMAT_NV12)?8u:0u)|
            (gpu.vendor<<16);
    }catch(...){return 0;}
}
int cv_encoder(Encoder** ptr,Format* format,unsigned source){
    PROTECT(auto e=std::make_unique<Encoder>(); e->init(*format,source);*ptr=e.release())
}
void cv_encoder_free(Encoder* p){delete p;}
int cv_encode(Encoder* p,unsigned wait,unsigned key,unsigned repeat,Frame* out){
    PROTECT(p->step(*out,wait,key!=0,repeat!=0))
}
int cv_rate(Encoder* p,unsigned kbps){PROTECT(p->change_rate(kbps))}
int cv_probe(Encoder* p,unsigned* values) {
    PROTECT(
        values[6]=p->source.desktopCount;values[7]=p->source.realFmt;
        ID3D11Texture2D* textures[2]{};textures[0]=p->source.snapshot.Get();textures[1]=reinterpret_cast<ID3D11Texture2D*>(p->frame->data[0]);
        for(int j=0;j<2;++j) {
            auto src=textures[j];REQUIRE(src);
            D3D11_TEXTURE2D_DESC d{};src->GetDesc(&d);
            auto cpu=p->gpu.texture(d.Width,d.Height,d.Format,0,true);
            p->gpu.ctx->CopyResource(cpu.Get(),src);
            D3D11_MAPPED_SUBRESOURCE m{};
            CHECK(p->gpu.ctx->Map(cpu.Get(),0,D3D11_MAP_READ,0,&m));
            const auto data=static_cast<unsigned char*>(m.pData);
            unsigned lo=255;unsigned hi=0;
            unsigned step=j==0?(p->source.linear?8:4):(p->fmt.encoding==Hdr?2:1);
            for(UINT y=0;y<d.Height;y+=17)for(UINT x=0;x<d.Width;x+=17){
                auto v=unsigned(data[size_t(y)*m.RowPitch+x*step+(step==4?2:step-1-(step==8?2:0))]);
                lo=std::min(lo,v);hi=std::max(hi,v);
            }
            p->gpu.ctx->Unmap(cpu.Get(),0);
            values[j*3]=d.Format;values[j*3+1]=lo;values[j*3+2]=hi;
        }
    )
}
}
