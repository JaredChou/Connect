#pragma once
#include "capture.hpp"
#include <chrono>

namespace video {
struct Encoder {
    Gpu gpu;
    Source source;
    Buffer frames,qsv;
    Codec codec;
    AvFrame frame,converted;
    Packet packet;
    Format fmt{};
    unsigned number=0;
    bool copy=false;
    std::vector<BYTE> i420;
    void init(Format& f,unsigned sourceMode){
        REQUIRE(f.encoding<=Hdr&&f.width>=240&&f.height>=144&&f.width<=3840&&f.height<=3840&&std::min(f.width,f.height)<=2160&&
            f.fps>=10&&f.fps<=144&&f.kbps>=250&&f.kbps<=100000);
        gpu.init();
        source.init(gpu,f,sourceMode);
        if(f.engine==Auto){
            switch(gpu.vendor){
                case 0x1002:case 0x1022:f.engine=Amd;break;
                case 0x10de:f.engine=Nvidia;break;
                case 0x8086:f.engine=Intel;break;
                default:f.engine=OpenH264;
            }
        }
        open_codec(f,sourceMode);
    }
    // Rate changes on AMF require a fresh codec. Keep the existing desktop
    // duplication session, shaders and last valid snapshot across the change.
    void change_rate(unsigned kbps){
        if(fmt.engine!=Amd){rate(kbps);return;}
        REQUIRE(kbps>=250&&kbps<=100000);
        auto next=fmt;next.kbps=kbps;
        packet.reset();converted.reset();frame.reset();codec.reset();
        source.cachedY.Reset();source.cachedUV.Reset();source.cached=nullptr;
        qsv.reset();frames.reset();number=0;
        open_codec(next,source.test?1u:0u);
    }
    void open_codec(Format f,unsigned sourceMode){
        fmt=f;
        bool main10=f.encoding==Hdr;
        std::string name(f.encoding==Avc?"h264_":"hevc_");
        switch(f.engine){
            case Amd: name+="amf";break;
            case Nvidia: name+="nvenc";break;
            case Intel:case IntelCopy:name+="qsv";break;
            case OpenH264:
                REQUIRE(f.encoding==Avc);
                i420.resize(size_t(f.width)*f.height*3/2);
                frame.raw=av_frame_alloc();converted.raw=av_frame_alloc();
                REQUIRE(frame.raw&&converted.raw);
                make_pool(AV_PIX_FMT_NV12);
                return;
            default:REQUIRE(false);
        }
        auto impl=avcodec_find_encoder_by_name(name.c_str()); REQUIRE(impl);
        codec.raw=avcodec_alloc_context3(impl);REQUIRE(codec.raw);
        codec->width=f.width;codec->height=f.height;
        codec->time_base={1,int(f.fps)};codec->framerate={int(f.fps),1};
        // A periodic AMF HEVC IDR briefly discards the detail accumulated in
        // a still menu. Keep a finite recovery point, but use on-demand IDRs
        // for normal decoder recovery and avoid a reset every two seconds.
        codec->gop_size=int(f.fps)*((f.engine==Amd||f.engine==Nvidia)&&f.encoding==Hevc?6:2);
        codec->max_b_frames=0;codec->refs=1;
        codec->flags|=AV_CODEC_FLAG_LOW_DELAY;
        codec->thread_count=1;
        rate(f.kbps);
        codec->color_range=AVCOL_RANGE_MPEG;
        codec->color_primaries=main10?AVCOL_PRI_BT2020:AVCOL_PRI_BT709;
        codec->color_trc=main10?AVCOL_TRC_SMPTE2084:AVCOL_TRC_BT709;
        codec->colorspace=main10?AVCOL_SPC_BT2020_NCL:AVCOL_SPC_BT709;
        codec->sw_pix_fmt=main10?AV_PIX_FMT_P010LE:AV_PIX_FMT_NV12;
        make_pool(codec->sw_pix_fmt);
        copy=f.engine==IntelCopy;
        if(f.engine==Intel){
            CHECK(av_hwdevice_ctx_create_derived(&qsv.raw,AV_HWDEVICE_TYPE_QSV,gpu.avdev,0));
            codec->pix_fmt=AV_PIX_FMT_QSV;
            CHECK(av_hwframe_ctx_create_derived(&codec->hw_frames_ctx,AV_PIX_FMT_QSV,qsv,frames,AV_HWFRAME_MAP_READ));
            codec->hw_device_ctx=av_buffer_ref(qsv);
        }else if(copy) codec->pix_fmt=codec->sw_pix_fmt;
        else{
            codec->pix_fmt=AV_PIX_FMT_D3D11;
            codec->hw_frames_ctx=av_buffer_ref(frames);
            codec->hw_device_ctx=av_buffer_ref(gpu.avdev);
        }
        auto opt=[&](const char* k,const char* v){CHECK(av_opt_set(codec->priv_data,k,v,0));};
        auto hint=[&](const char* k,const char* v){av_opt_set(codec->priv_data,k,v,0);};
        switch(f.engine){
            case Amd:{
                // Balanced improves fine strokes on ordinary SDR streams at
                // a fraction of a millisecond on the tested AMF path. Leave
                // high-refresh, UHD and Main10 on the lower-cost preset.
                const bool balanced=f.encoding==Hevc && f.fps<=60 && f.width*f.height<=2560*1440;
                opt("usage","ultralowlatency");
                if(!balanced || av_opt_set(codec->priv_data,"quality","balanced",0)<0)
                    opt("quality","speed");
                opt("rc","cbr");
#ifdef CONNECT_QA
                // The synthetic quality sweep is never enabled for desktop capture.
                if(sourceMode>=7&&sourceMode<=12){
                    const char* presets[]={"speed","balanced","quality"};
                    opt("quality",presets[(sourceMode-7)%3]);
                    if(sourceMode>=10)codec->rc_buffer_size*=2;
                }
#endif
                opt("latency","1");opt("async_depth","1");opt("forced_idr","1");
                hint("preanalysis","0"); hint("preencode","0");hint("filler_data","0");
                if(f.encoding!=Avc){opt("header_insertion_mode","gop");opt("bitdepth",main10?"10":"8");}
                break;
            }
            case Nvidia:
                opt("preset",f.fps<=60&&f.width*f.height<=2560*1440?"p4":"p2");opt("tune","ull");opt("rc","cbr");opt("zerolatency","1");
                opt("delay","0");opt("rc-lookahead","0");opt("forced-idr","1");
                opt("surfaces","4");hint("multipass","disabled");hint("no-scenecut","1");
                if(main10)opt("profile","main10");
                break;
            case Intel:case IntelCopy:
                opt("preset","veryfast");opt("async_depth","1");
                hint("low_delay_brc","1");hint("look_ahead","0");hint("forced_idr","1");
                if(main10)hint("profile","main10");
                break;
            default:break;
        }
        CHECK(avcodec_open2(codec,impl,nullptr));
        frame.raw=av_frame_alloc();converted.raw=av_frame_alloc();packet.raw=av_packet_alloc();
        REQUIRE(frame.raw&&converted.raw&&packet.raw);
    }
    void make_pool(AVPixelFormat pix){
        frames.raw=av_hwframe_ctx_alloc(gpu.avdev);REQUIRE(frames.raw);
        auto pool=reinterpret_cast<AVHWFramesContext*>(frames->data);
        pool->format=AV_PIX_FMT_D3D11;pool->sw_format=pix;
        pool->width=fmt.width;pool->height=fmt.height;
        pool->initial_pool_size=0;
        static_cast<AVD3D11VAFramesContext*>(pool->hwctx)->BindFlags=D3D11_BIND_RENDER_TARGET;
        CHECK(av_hwframe_ctx_init(frames));
    }
    void rate(unsigned kbps){
        REQUIRE(codec.raw);
        REQUIRE(kbps>=250&&kbps<=100000);
        codec->bit_rate=codec->rc_max_rate=codec->rc_min_rate=int64_t(kbps)*1000;
        // Give detailed key pictures two frame budgets at constrained
        // rates. No lookahead or extra frame is added to the encoder.
        const int burst=fmt.fps<=60 && kbps<12000 && fmt.engine==Nvidia ? 2 : 1;
        codec->rc_buffer_size=int(codec->bit_rate)/int(fmt.fps)*burst;
        fmt.kbps=kbps;
    }
    void step(Frame& out,UINT waitMs,bool force,bool repeat){
        out={};if(packet.raw)av_packet_unref(packet);
        const auto begin=std::chrono::steady_clock::now();
        if(!source.acquire(gpu,repeat,waitMs))return;
        if(waitMs)out.waited=unsigned(std::chrono::duration_cast<std::chrono::microseconds>(std::chrono::steady_clock::now()-begin).count());
        av_frame_unref(frame);av_frame_unref(converted);
        CHECK(av_hwframe_get_buffer(frames,frame,0));
        auto tex=reinterpret_cast<ID3D11Texture2D*>(frame->data[0]);
        REQUIRE(tex);
        source.convert(gpu,fmt,tex,UINT(uintptr_t(frame->data[1])));
        if(fmt.engine==OpenH264){
            converted->format=AV_PIX_FMT_NV12;
            CHECK(av_hwframe_transfer_data(converted,frame,0));
            const auto w=fmt.width,h=fmt.height;
            BYTE* y=i420.data();BYTE* u=y+size_t(w)*h;BYTE* v=u+size_t(w)*h/4;
            for(unsigned j=0;j<h;++j)memcpy(y+size_t(w)*j,converted->data[0]+ptrdiff_t(j)*converted->linesize[0],w);
            for(unsigned j=0;j<h/2;++j){
                auto src=converted->data[1]+ptrdiff_t(j)*converted->linesize[1];
                for(unsigned i=0;i<w/2;++i){*u++=src[i*2];*v++=src[i*2+1];}
            }
            out.ptr=i420.data();out.length=unsigned(i420.size());out.sequence=number++;out.bytes=number;return;
        }
        AVFrame* input=frame;
        if(copy){
            converted->format=codec->sw_pix_fmt;
            CHECK(av_hwframe_transfer_data(converted,frame,0));
            input=converted;
        }else if(fmt.engine==Intel){
            converted->format=AV_PIX_FMT_QSV;
            converted->hw_frames_ctx=av_buffer_ref(codec->hw_frames_ctx);
            CHECK(av_hwframe_map(converted,frame,AV_HWFRAME_MAP_READ));
            input=converted;
        }
        input->pts=number++;input->duration=1;
        input->colorspace=codec->colorspace;input->color_range=codec->color_range;
        input->color_trc=codec->color_trc;input->color_primaries=codec->color_primaries;
        input->pict_type=force?AV_PICTURE_TYPE_I:AV_PICTURE_TYPE_NONE;
        if(force)input->flags|=AV_FRAME_FLAG_KEY;
        CHECK(avcodec_send_frame(codec,input));
        auto hr=avcodec_receive_packet(codec,packet);
        if(hr==AVERROR(EAGAIN))return;
        CHECK(hr);
        REQUIRE(packet->size>0 && packet->size<=4*1024*1024);
        out.ptr=packet->data; out.length=packet->size;
        out.key=(packet->flags&AV_PKT_FLAG_KEY)!=0;
        out.sequence=packet->pts>=0?unsigned(packet->pts):number-1;
        out.bytes=number;
    }
};
}
