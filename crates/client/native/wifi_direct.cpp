// A private, temporary Wi-Fi Direct group. No legacy AP, Internet
// sharing, saved SSID/password, system route or firewall changes.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <winsock2.h>
#include <windows.h>
#include <ws2tcpip.h>
#include <commctrl.h>
#include <winrt/Windows.Foundation.h>
#include <winrt/Windows.Foundation.Collections.h>
#include <winrt/Windows.Devices.Enumeration.h>
#include <winrt/Windows.Devices.WiFiDirect.h>
#include <winrt/Windows.Networking.h>
#include <winrt/Windows.Storage.Streams.h>
#include <array>
#include <memory>
#include <mutex>
#include <string>
#include <algorithm>
#include <vector>

namespace {
using namespace winrt;
using namespace Windows::Foundation;
using namespace Windows::Devices::WiFiDirect;
using namespace Windows::Devices::Enumeration;
using namespace Windows::Storage::Streams;
using Token=std::array<uint8_t,16>;
using Report=void (*)(void*,uint32_t,uint32_t);
struct Apartment {
    Apartment(){winrt::init_apartment(apartment_type::single_threaded);}
    ~Apartment(){winrt::uninit_apartment();}
};
struct Clock {
    HANDLE stop;
    ULONGLONG end=GetTickCount64()+28000;
    bool done() const {return GetTickCount64()>=end || WaitForSingleObject(stop,0)!=WAIT_TIMEOUT;}
    bool pump(DWORD ms=24) const {
        if(done())return false;
        auto result=MsgWaitForMultipleObjectsEx(1,&stop,ms,QS_ALLINPUT,MWMO_INPUTAVAILABLE);
        if(result==WAIT_OBJECT_0||result==WAIT_FAILED)return false;
        MSG msg{};
        while(PeekMessageW(&msg,nullptr,0,0,PM_REMOVE)){
            if(msg.message==WM_QUIT||done())return false;
            TranslateMessage(&msg);DispatchMessageW(&msg);
        }
        return !done();
    }
    template<class T> auto get(T task) const {
        while(task.Status()==AsyncStatus::Started){
            if(!pump()){
                task.Cancel();
                throw hresult_canceled();
            }
        }
        return task.GetResults();
    }
};
IBuffer bytes(array_view<uint8_t const> value){
    DataWriter writer;writer.WriteBytes(value);
    return writer.DetachBuffer();
}
// Locally administered identifier. A rotating tag locates this particular
// session. It is public for the duration of discovery and never authenticates
// a peer. Authentication remains mutual TLS over the resulting sockets.
constexpr std::array<uint8_t,3> localId{0x02,0x43,0x4e};
WiFiDirectInformationElement makeTag(const Token& token){
    WiFiDirectInformationElement ie;
    ie.Oui(bytes(localId));ie.OuiType(1);
    ie.Value(bytes(token));
    return ie;
}
bool match(const WiFiDirectInformationElement& ie,const Token& expected) {
    auto oui=ie.Oui(),data=ie.Value();
    if(!oui||!data||oui.Length()!=3||ie.OuiType()!=1||data.Length()!=16)return false;
    std::array<uint8_t,3> a{};Token b{};
    DataReader::FromBuffer(oui).ReadBytes(a);
    DataReader::FromBuffer(data).ReadBytes(b);
    return a==localId && b==expected;
}
struct Beacon{
    WiFiDirectAdvertisementPublisher publisher;
    WiFiDirectConnectionListener listener;
    Beacon(const Token& tag,bool host){
        auto ad=publisher.Advertisement();
        ad.IsAutonomousGroupOwnerEnabled(false);
        ad.LegacySettings().IsEnabled(false);
        ad.ListenStateDiscoverability(host?WiFiDirectAdvertisementListenStateDiscoverability::Normal:
            WiFiDirectAdvertisementListenStateDiscoverability::None);
        if(host)ad.InformationElements().Append(makeTag(tag));
    }
    void stop() noexcept{try{if(publisher.Status()==WiFiDirectAdvertisementPublisherStatus::Started)publisher.Stop();}catch(...){}}
    ~Beacon(){stop();}
};


// Keep the device name out of the network protocol and diagnostics.
// This native dialog runs on the Wi-Fi STA; the normal UI remains usable.
HRESULT CALLBACK dialogTimer(HWND h,UINT what,WPARAM,LPARAM,LONG_PTR state){
    if(what==TDN_TIMER && reinterpret_cast<const Clock*>(state)->done())
        PostMessageW(h,TDM_CLICK_BUTTON,IDCANCEL,0);
    return S_OK;
}
bool confirm(const DeviceInformation& item,const Clock& clock){
    std::wstring name(item.Name());
    if(name.size()>50)name.resize(50);
    for(auto& c:name)if(c<32||c==127||(c>=0x202a&&c<=0x202e)||(c>=0x2066&&c<=0x2069))c=L' ';
    if(name.empty())return false;
    auto content=L"附近设备  "+name+L"\n\n请与朋友核对 Windows 设备名称。取消后将自动尝试普通网络。";
    TASKDIALOGCONFIG config{};
    config.cbSize=sizeof(config);
    config.dwFlags=TDF_ALLOW_DIALOG_CANCELLATION|TDF_CALLBACK_TIMER|TDF_SIZE_TO_CONTENT;
    config.dwCommonButtons=TDCBF_YES_BUTTON|TDCBF_CANCEL_BUTTON;
    config.nDefaultButton=IDCANCEL;
    config.pszWindowTitle=L"Connect · 附近连接";
    config.pszMainInstruction=L"允许这台电脑建立 Wi-Fi Direct 连接？";
    config.pszContent=content.c_str();
    config.pfCallback=dialogTimer;
    config.lpCallbackData=reinterpret_cast<LONG_PTR>(&clock);
    int selected=IDCANCEL;
    return SUCCEEDED(TaskDialogIndirect(&config,&selected,nullptr,nullptr)) &&
           selected==IDYES && !clock.done();
}
struct Pending {
    std::mutex lock;
    WiFiDirectConnectionRequest incoming{nullptr};
    DeviceInformation found{nullptr};
    bool closed=false;
    void incomingRequest(WiFiDirectConnectionRequest request){
        std::lock_guard guard(lock);
        if(!closed && !incoming)incoming=std::move(request);
        else if(request)request.Close();
    }
};
struct Discovery {
    std::shared_ptr<Pending> state=std::make_shared<Pending>();
    WiFiDirectConnectionListener::ConnectionRequested_revoker listener{};
    DeviceWatcher watcher{nullptr};
    DeviceWatcher::Added_revoker added{};
    DeviceWatcher::Updated_revoker updated{};
    DeviceWatcher::Removed_revoker removed{};
    DeviceWatcher::EnumerationCompleted_revoker enumerated{};
    WiFiDirectConnectionRequest request{nullptr};
    void halt() noexcept{
        try{
            {std::lock_guard guard(state->lock);state->closed=true;}
            listener.revoke();
            if(watcher){
                added.revoke();updated.revoke();removed.revoke();enumerated.revoke();
                auto s=watcher.Status();
                if(s==DeviceWatcherStatus::Started||s==DeviceWatcherStatus::EnumerationCompleted)
                    watcher.Stop();
                watcher=nullptr;
            }
        }catch(...){}
    }
    ~Discovery(){halt();try{if(request)request.Close();}catch(...){}}
    void listen(Beacon& beacon){
        listener=beacon.listener.ConnectionRequested(auto_revoke,[p=state](auto const&,auto const& e) noexcept{
            try{p->incomingRequest(e.GetConnectionRequest());}catch(...){}
        });
    }
    void find(const Token& token){
        auto selector=WiFiDirectDevice::GetDeviceSelector(WiFiDirectDeviceSelectorType::AssociationEndpoint);
        watcher=DeviceInformation::CreateWatcher(selector,{L"System.Devices.WiFiDirect.InformationElements"});
        auto devices=std::make_shared<std::vector<DeviceInformation>>();
        auto check=[p=state,token](const DeviceInformation& item){
            for(auto const& ie:WiFiDirectInformationElement::CreateFromDeviceInformation(item))
                if(match(ie,token)){p->found=item;break;}
        };
        added=watcher.Added(auto_revoke,[p=state,check,devices](auto const&,DeviceInformation const& item) noexcept{
            try{
                std::lock_guard guard(p->lock);
                if(p->closed||p->found)return;
                if(devices->size()<64)devices->push_back(item);
                check(item);
            }catch(...){}
        });
        updated=watcher.Updated(auto_revoke,[p=state,check,devices](auto const&,DeviceInformationUpdate const& e) noexcept{
            try{
                std::lock_guard guard(p->lock);
                if(p->closed||p->found)return;
                for(auto& item:*devices)if(item.Id()==e.Id()){item.Update(e);check(item);break;}
            }catch(...){}
        });
        removed=watcher.Removed(auto_revoke,[p=state,devices](auto const&,DeviceInformationUpdate const& e) noexcept{
            try{
                std::lock_guard guard(p->lock);
                if(p->closed)return;
                devices->erase(std::remove_if(devices->begin(),devices->end(),
                    [&](const auto& item){return item.Id()==e.Id();}),devices->end());
            }catch(...){}
        });
        enumerated=watcher.EnumerationCompleted(auto_revoke,[](auto const&,auto const&) noexcept{});
        watcher.Start();
    }
    DeviceInformation wait(const Beacon& beacon,const Clock& clock){
        auto limit=GetTickCount64()+11000;
        while(GetTickCount64()<limit && clock.pump(40)){
            if(beacon.publisher.Status()!=WiFiDirectAdvertisementPublisherStatus::Started)break;
            if(watcher && watcher.Status()==DeviceWatcherStatus::Aborted)break;
            std::lock_guard guard(state->lock);
            if(state->incoming){state->closed=true;request=std::move(state->incoming);return request.DeviceInformation();}
            if(state->found)return state->found;
        }
        return nullptr;
    }
};
struct Session {
    WiFiDirectDevice device{nullptr};
    ~Session(){try{if(device)device.Close();}catch(...){}}
};
int run(bool host,const Token& token,Clock& clock,void* ctx,Report report){
    Beacon beacon(token,host);
    Discovery query;
    if(host)query.listen(beacon);
    beacon.publisher.Start();
    if(beacon.publisher.Status()!=WiFiDirectAdvertisementPublisherStatus::Started)return 1;
    if(!host)query.find(token);
    auto item=query.wait(beacon,clock);
    // Keep the Windows listener registered while a selected incoming request
    // is being paired. Other requests are declined by the closed gate.
    if(!host)query.halt();
    if(!item||clock.done())return 2;
    // Never automatically approve an unsolicited incoming device. The
    // connecting end only selects the exact in-band advertisement for
    // this accepted call. Windows owns and confirms any pairing.
    if(host && !confirm(item,clock))return 3;
    Session session;
    try{
        auto pairing=item.Pairing();
        if(!pairing)return 4;
        if(!pairing.IsPaired()){
            if(!pairing.CanPair())return 4;
            auto result=clock.get(pairing.PairAsync()).Status();
            if(result!=DevicePairingResultStatus::Paired && result!=DevicePairingResultStatus::AlreadyPaired)
                return result==DevicePairingResultStatus::PairingCanceled?3:4;
        }
        if(clock.done())return 6;
        session.device=clock.get(WiFiDirectDevice::FromIdAsync(item.Id()));
    }catch(hresult_canceled const&){return 6;}catch(...){return 4;}
    if(!session.device)return 4;
    query.halt();
    beacon.stop();
    auto limit=GetTickCount64()+2200;
    while(!clock.done() && GetTickCount64()<limit){
        for(const auto& pair:session.device.GetConnectionEndpointPairs()){
            auto local=pair.LocalHostName(),peer=pair.RemoteHostName();
            IN_ADDR a{},b{};
            if(!local||!peer||InetPtonW(AF_INET,local.CanonicalName().c_str(),&a)!=1 ||
                InetPtonW(AF_INET,peer.CanonicalName().c_str(),&b)!=1||a.s_addr==b.s_addr)continue;
            report(ctx,ntohl(a.s_addr),ntohl(b.s_addr));
            // No polling timer once a link exists. Dropping the application
            // owner signals this event even if the call is aborted.
            clock.end=~ULONGLONG(0);
            while(clock.pump(INFINITE)){}
            return 0;
        }
        if(!clock.pump(65))break;
    }
    return 5;
}

}
extern "C" int cn_wifi_link(int role,const uint8_t* tag,HANDLE stop,void* ctx,Report report) noexcept try{
    Apartment apt;
    Clock clock{stop};
    Token token{};std::copy_n(tag,token.size(),token.begin());
#ifdef CONNECT_QA
    if(role==3){
        Beacon test(token,true);
        auto deny=test.listener.ConnectionRequested(auto_revoke,[](auto const&,auto const& e) noexcept{
            try{e.GetConnectionRequest().Close();}catch(...){}
        });
        test.publisher.Start();
        if(test.publisher.Status()!=WiFiDirectAdvertisementPublisherStatus::Started)return 1;
        auto until=GetTickCount64()+1850;
        while(GetTickCount64()<until && clock.pump(25)){}
        test.stop();
        if(test.publisher.Status()!=WiFiDirectAdvertisementPublisherStatus::Stopped)return 5;
        report(ctx,0x0a000001,0x0a000002);
        return 0;
    }
    if(role==2){
        Beacon test(token,true);
        auto ie=test.publisher.Advertisement().InformationElements().GetAt(0);
        auto selector=WiFiDirectDevice::GetDeviceSelector(WiFiDirectDeviceSelectorType::AssociationEndpoint);
        if(selector.empty()||!match(ie,token))return 1;
        token[1]^=1;
        if(match(ie,token))return 1;
        report(ctx,0x0a000001,0x0a000002);
        return 0;
    }
#endif
    if(role!=0&&role!=1)return 1;
    return run(role==1,token,clock,ctx,report);
}catch(winrt::hresult_canceled const&){return 6;}
catch(...){return 1;}
