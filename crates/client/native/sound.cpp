// Shared event-driven WASAPI output. Only use the endpoint's native stereo
// float format. CPAL handles rate conversion and other speaker layouts.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <windows.h>
#include <mmdeviceapi.h>
#include <audioclient.h>
#include <audiopolicy.h>
#include <endpointvolume.h>
#include <ks.h>
#include <ksmedia.h>
#include <avrt.h>
#include <wrl/client.h>
#include <algorithm>
#include <memory>
#include <string>
using Microsoft::WRL::ComPtr;
namespace {
struct Co {
    HRESULT status=CoInitializeEx(nullptr,COINIT_MULTITHREADED);
    ~Co(){if(SUCCEEDED(status))CoUninitialize();}
};
struct Wake{
    HANDLE event=CreateEventW(nullptr,FALSE,FALSE,nullptr);
    ~Wake(){if(event)CloseHandle(event);}
};
struct Priority{
    DWORD index=0;
    HANDLE task=AvSetMmThreadCharacteristicsW(L"Audio",&index);
    ~Priority(){if(task)AvRevertMmThreadCharacteristics(task);}
};
using Callback=int(*)(void*,float*,UINT32,UINT32);
#define NEED(expr) do{if(!(expr))return false;}while(0)
#define OK(expr) NEED(SUCCEEDED(expr))
bool run(void *ctx,Callback render,bool muted){
    Co apartment;OK(apartment.status);
    Wake wake;NEED(wake.event);
    ComPtr<IMMDeviceEnumerator> enumerator;
    OK(CoCreateInstance(__uuidof(MMDeviceEnumerator),nullptr,CLSCTX_ALL,IID_PPV_ARGS(&enumerator)));
    ComPtr<IMMDevice> dev;OK(enumerator->GetDefaultAudioEndpoint(eRender,eConsole,&dev));
    ComPtr<IAudioClient3> client;
    OK(dev->Activate(__uuidof(IAudioClient3),CLSCTX_ALL,nullptr,reinterpret_cast<void**>(client.GetAddressOf())));
    WAVEFORMATEX *f=nullptr;
    OK(client->GetMixFormat(&f));
    std::unique_ptr<WAVEFORMATEX,decltype(&CoTaskMemFree)> release(f,&CoTaskMemFree);
    NEED(f&&f->nChannels==2&&f->nSamplesPerSec==48000&&f->nBlockAlign==8&&f->wBitsPerSample==32);
    if(f->wFormatTag==WAVE_FORMAT_EXTENSIBLE&&f->cbSize>=22){
        auto ext=reinterpret_cast<WAVEFORMATEXTENSIBLE*>(f);
        NEED(IsEqualGUID(ext->SubFormat,KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)&&ext->dwChannelMask==3);
    }else{NEED(f->wFormatTag==WAVE_FORMAT_IEEE_FLOAT);}
    UINT32 normal{},step{},low{},high{};
    OK(client->GetSharedModeEnginePeriod(f,&normal,&step,&low,&high));
    NEED(step&&step<=960&&low>0&&low<=high&&high<=4800&&normal>=low&&normal<=high);
    UINT32 period=std::clamp(((240u+step-1)/step)*step,low,normal);
    if(period%step)period=normal;
    OK(client->InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK,period,f,nullptr));
    OK(client->SetEventHandle(wake.event));
    UINT32 capacity=0;OK(client->GetBufferSize(&capacity));
    NEED(capacity>=period&&period<=960);
    REFERENCE_TIME latency=0;OK(client->GetStreamLatency(&latency));
    ComPtr<IAudioRenderClient> sink;OK(client->GetService(IID_PPV_ARGS(&sink)));
    // Keep roughly one engine period buffered, not the full driver ring.
    const UINT32 goal=std::min(capacity,period+std::min(48u,period/8));
    BYTE *p=nullptr;OK(sink->GetBuffer(goal,&p));
    OK(sink->ReleaseBuffer(goal,AUDCLNT_BUFFERFLAGS_SILENT));
    Priority priority;
    OK(client->Start());
    if(!render(ctx,nullptr,period,UINT32(std::clamp<REFERENCE_TIME>(latency/10000,0,120)))){
        client->Stop();return true;
    }
    unsigned misses=0;
    while(true){
        DWORD code=WaitForSingleObject(wake.event,80);
        if(code==WAIT_TIMEOUT){
            if(!render(ctx,nullptr,0,0))break;
            NEED(++misses<6);continue;
        }
        NEED(code==WAIT_OBJECT_0);misses=0;
        UINT32 pad=0;OK(client->GetCurrentPadding(&pad));
        if(pad>=goal){if(!render(ctx,nullptr,0,0))break;continue;}
        UINT32 frames=goal-pad;
        OK(sink->GetBuffer(frames,&p));
        const UINT32 delay=UINT32(std::clamp<REFERENCE_TIME>(latency/10000+pad/48,0,120));
        bool running=render(ctx,reinterpret_cast<float*>(p),frames,delay)!=0;
        OK(sink->ReleaseBuffer(frames,muted||!running?AUDCLNT_BUFFERFLAGS_SILENT:0));
        if(!running)break;
    }
    client->Stop();
    return true;
}
}
extern "C" int cn_audio_stream(void *ctx,Callback render,int muted) noexcept{
    try{return run(ctx,render,muted!=0)?1:0;}catch(...){return 0;}
}
// Read the same post-DTS, pre-speaker stream as SpatialRelay. Pin the
// current render endpoint by ID so default-device changes cannot silently
// route a different stream into this source. Never request a capture device.
namespace {
using CaptureCb=int(*)(void*,const float*,UINT32,UINT32);
bool spatial(void *ctx,const wchar_t *id,CaptureCb send){
    Co apartment; OK(apartment.status);
    Wake wake; NEED(wake.event);
    ComPtr<IMMDeviceEnumerator> enumerator;
    OK(CoCreateInstance(__uuidof(MMDeviceEnumerator),nullptr,CLSCTX_ALL,IID_PPV_ARGS(&enumerator)));
    ComPtr<IMMDevice> dev; OK(enumerator->GetDefaultAudioEndpoint(eRender,eConsole,&dev));
    LPWSTR name{}; OK(dev->GetId(&name));
    std::unique_ptr<wchar_t,decltype(&CoTaskMemFree)> freeId(name,&CoTaskMemFree);
    NEED(id && name && !_wcsicmp(id,name));
    auto marker=std::wstring(L"Local\\SpatialRelay.Active.v1.")+name;
    HANDLE active=OpenEventW(SYNCHRONIZE,FALSE,marker.c_str());
    std::unique_ptr<void,decltype(&CloseHandle)> eventGuard(active,&CloseHandle);
    NEED(active && WaitForSingleObject(active,0)==WAIT_OBJECT_0);
    ComPtr<IAudioClient2> client;
    OK(dev->Activate(__uuidof(IAudioClient2),CLSCTX_ALL,nullptr,reinterpret_cast<void**>(client.GetAddressOf())));
    WAVEFORMATEX *f=nullptr; OK(client->GetMixFormat(&f));
    std::unique_ptr<WAVEFORMATEX,decltype(&CoTaskMemFree)> freeFmt(f,&CoTaskMemFree);
    NEED(f&&f->nChannels==2&&f->nSamplesPerSec==48000&&f->nBlockAlign==8&&f->wBitsPerSample==32);
    if(f->wFormatTag==WAVE_FORMAT_EXTENSIBLE&&f->cbSize>=22){
        auto ext=reinterpret_cast<WAVEFORMATEXTENSIBLE*>(f);
        NEED(IsEqualGUID(ext->SubFormat,KSDATAFORMAT_SUBTYPE_IEEE_FLOAT)&&ext->dwChannelMask==3);
    }else{NEED(f->wFormatTag==WAVE_FORMAT_IEEE_FLOAT);}
    AudioClientProperties prop{};
    prop.cbSize=sizeof(prop); prop.eCategory=AudioCategory_Other;
    prop.Options=AUDCLNT_STREAMOPTIONS_POST_VOLUME_LOOPBACK;
    OK(client->SetClientProperties(&prop));
    OK(client->Initialize(AUDCLNT_SHAREMODE_SHARED,AUDCLNT_STREAMFLAGS_EVENTCALLBACK|AUDCLNT_STREAMFLAGS_LOOPBACK,300000,0,f,nullptr));
    OK(client->SetEventHandle(wake.event));
    ComPtr<IAudioCaptureClient> capture; OK(client->GetService(IID_PPV_ARGS(&capture)));
    Priority priority; OK(client->Start());
    if(!send(ctx,nullptr,0,1))return true;
    for(;;){
        auto wait=WaitForSingleObject(wake.event,50);
        NEED(wait==WAIT_TIMEOUT||wait==WAIT_OBJECT_0);
        NEED(WaitForSingleObject(active,0)==WAIT_OBJECT_0);
        if(!send(ctx,nullptr,0,0))break;
        for(;;){
            UINT32 n=0;OK(capture->GetNextPacketSize(&n)); if(!n)break;
            BYTE *buf=nullptr;DWORD flags=0;
            OK(capture->GetBuffer(&buf,&n,&flags,nullptr,nullptr));
            const float *pcm=(flags&AUDCLNT_BUFFERFLAGS_SILENT)?nullptr:reinterpret_cast<const float*>(buf);
            const int keep=send(ctx,pcm,n,flags);
            OK(capture->ReleaseBuffer(n)); if(!keep)return true;
        }
    }
    client->Stop();return true;
}
}
extern "C" int cn_pre_correction(void* ctx,const wchar_t *id,CaptureCb cb) noexcept{
    try{return spatial(ctx,id,cb)?1:0;}catch(...){return 0;}
}
// Read only. Bit 0 is the current output, bit 1 Connect's own session.
// Bits 2/3 indicate a successful query. Never touch other apps' volumes.
extern "C" unsigned cn_audio_mute() noexcept {
    Co apartment;
    if(FAILED(apartment.status)&&apartment.status!=RPC_E_CHANGED_MODE)return 0;
    ComPtr<IMMDeviceEnumerator> enumerator;
    ComPtr<IMMDevice> dev;
    if(FAILED(CoCreateInstance(__uuidof(MMDeviceEnumerator),nullptr,CLSCTX_ALL,IID_PPV_ARGS(&enumerator)))||
       FAILED(enumerator->GetDefaultAudioEndpoint(eRender,eConsole,&dev)))return 0;
    unsigned flags=0;
    BOOL mute=FALSE;
    float volume=1.f;
    ComPtr<IAudioEndpointVolume> endpoint;
    if(SUCCEEDED(dev->Activate(__uuidof(IAudioEndpointVolume),CLSCTX_ALL,nullptr,reinterpret_cast<void**>(endpoint.GetAddressOf())))&&
       SUCCEEDED(endpoint->GetMute(&mute))&&SUCCEEDED(endpoint->GetMasterVolumeLevelScalar(&volume)))
        flags |= 4 | ((mute||volume<=0.0001f)?1:0);
    ComPtr<IAudioSessionManager2> mgr;
    ComPtr<IAudioSessionEnumerator> list;
    int count=0;
    if(FAILED(dev->Activate(__uuidof(IAudioSessionManager2),CLSCTX_ALL,nullptr,reinterpret_cast<void**>(mgr.GetAddressOf())))||
       FAILED(mgr->GetSessionEnumerator(&list))||FAILED(list->GetCount(&count)))return flags;
    for(int i=0;i<count&&i<256;++i){
        ComPtr<IAudioSessionControl> s;
        ComPtr<IAudioSessionControl2> detail;
        ComPtr<ISimpleAudioVolume> simple;
        DWORD pid=0;
        AudioSessionState state{};
        if(SUCCEEDED(list->GetSession(i,&s))&&SUCCEEDED(s.As(&detail))&&
           SUCCEEDED(detail->GetProcessId(&pid))&&pid==GetCurrentProcessId()&&
           SUCCEEDED(s->GetState(&state))&&state==AudioSessionStateActive&&
           SUCCEEDED(s.As(&simple))&&SUCCEEDED(simple->GetMute(&mute))&&SUCCEEDED(simple->GetMasterVolume(&volume))){
            flags|=8|((mute||volume<=0.0001f)?2:0);
            break;
        }
    }
    return flags;
}
