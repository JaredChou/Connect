// Only the short-lived, explicitly elevated adapter subprocess uses these calls.
// Neither the desktop client nor the audio/video engines run elevated.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <wintun.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <algorithm>
#include <array>
#include <memory>
#include <cstdint>
#include <cstring>

namespace {
struct Adapter {
    HMODULE dll = nullptr;
    WINTUN_CREATE_ADAPTER_FUNC *create = nullptr;
    WINTUN_GET_ADAPTER_LUID_FUNC *getLuid = nullptr;
    WINTUN_CLOSE_ADAPTER_FUNC *close = nullptr;
    WINTUN_START_SESSION_FUNC *start = nullptr;
    WINTUN_END_SESSION_FUNC *end = nullptr;
    WINTUN_GET_READ_WAIT_EVENT_FUNC *event = nullptr;
    WINTUN_RECEIVE_PACKET_FUNC *receive = nullptr;
    WINTUN_RELEASE_RECEIVE_PACKET_FUNC *release = nullptr;
    WINTUN_ALLOCATE_SEND_PACKET_FUNC *allocate = nullptr;
    WINTUN_SEND_PACKET_FUNC *send = nullptr;
    WINTUN_ADAPTER_HANDLE adapter = nullptr;
    WINTUN_SESSION_HANDLE session = nullptr;
    MIB_UNICASTIPADDRESS_ROW local{};
    std::array<MIB_IPFORWARD_ROW2,256> peers{};
    std::array<bool,256> installed{};
    HANDLE stopped = nullptr;
    bool addressAdded = false;

    ~Adapter() {
        if (session) end(session);
        for (unsigned i=2; i<255; ++i)
            if (installed[i]) DeleteIpForwardEntry2(&peers[i]);
        if (addressAdded) DeleteUnicastIpAddressEntry(&local);
        if (adapter) close(adapter);
        if (stopped) CloseHandle(stopped);
        if (dll) FreeLibrary(dll);
    }

    bool load(const wchar_t *path) {
        dll=LoadLibraryExW(path,nullptr,LOAD_LIBRARY_SEARCH_SYSTEM32);
        if (!dll) return false;
#define GET(field, name) field=reinterpret_cast<decltype(field)>(GetProcAddress(dll,"Wintun" #name)); if (!field) return false
        GET(create,CreateAdapter);
        GET(getLuid,GetAdapterLUID);
        GET(close,CloseAdapter);
        GET(start,StartSession);
        GET(end,EndSession);
        GET(event,GetReadWaitEvent);
        GET(receive,ReceivePacket);
        GET(release,ReleaseReceivePacket);
        GET(allocate,AllocateSendPacket);
        GET(send,SendPacket);
#undef GET
        return true;
    }
    // Never take precedence over an existing private network, e.g. Tailscale.
    static bool unused(uint32_t a,uint32_t b) {
        MIB_IPFORWARD_TABLE2* table=nullptr;
        if (GetIpForwardTable2(AF_INET,&table)!=NO_ERROR) return false;
        bool ok=true;
        for (ULONG i=0;i<table->NumEntries;++i) {
            auto& prefix=table->Table[i].DestinationPrefix;
            auto n=prefix.PrefixLength;
            if (n<8 || n>32) continue;
            const auto mask=~uint32_t(0)<<(32-n);
            auto base=ntohl(prefix.Prefix.Ipv4.sin_addr.S_un.S_addr)&mask;
            if ((a&mask)==base || (b&mask)==base){ok=false;break;}
        }
        FreeMibTable(table);
        return ok;
    }
    // Requests from the parent never carry a gateway or prefix. Only exact
    // host routes on our own transient interface in our own /24 are possible.
    unsigned change(uint32_t remote, bool add) {
        const auto me=ntohl(local.Address.Ipv4.sin_addr.S_un.S_addr);
        const auto index=remote&255u;
        if (!addressAdded || remote==me || (remote>>8)!=(me>>8) || index<2 || index>254) return 7;
        auto& peer=peers[index];
        if (installed[index]==add) return 0;
        if (add) {
            if (!unused(remote,remote)) return 2;
            InitializeIpForwardEntry(&peer);
            peer.InterfaceLuid=local.InterfaceLuid;
            peer.DestinationPrefix.Prefix.Ipv4.sin_family=AF_INET;
            peer.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr=htonl(remote);
            peer.DestinationPrefix.PrefixLength=32;
            peer.NextHop.Ipv4.sin_family=AF_INET;
            peer.Metric=1;peer.Protocol=MIB_IPPROTO_NETMGMT;
            if (CreateIpForwardEntry2(&peer)!=NO_ERROR) return 7;
        } else {
            const auto status=DeleteIpForwardEntry2(&peer);
            if (status!=NO_ERROR && status!=ERROR_NOT_FOUND) return 7;
        }
        installed[index]=add;
        return 0;
    }
    unsigned configure(const wchar_t *path, uint32_t me, uint32_t remote, unsigned mtu) {
        if (!unused(me,remote)) return 2;
        if (!load(path)) return 3;
        stopped=CreateEventW(nullptr,TRUE,FALSE,nullptr);
        if (!stopped) return 4;
        static constexpr GUID identifier{0x2ddda8c1,0x3870,0x40d5,{0x85,0x02,0x6d,0x30,0xb7,0x29,0x3c,0xa9}};
        adapter=create(L"Connect Open LAN",L"Connect Open",&identifier);
        if (!adapter) return 4;
        NET_LUID id{};
        getLuid(adapter,&id);
        MIB_IPINTERFACE_ROW network{};
        InitializeIpInterfaceEntry(&network);
        network.InterfaceLuid=id; network.Family=AF_INET;
        if (GetIpInterfaceEntry(&network)!=NO_ERROR) return 5;
        // Network settings apply exclusively to this new, ephemeral interface.
        network.SitePrefixLength=0; network.NlMtu=mtu;
        network.ForwardingEnabled=FALSE;
        network.WeakHostSend=FALSE;network.WeakHostReceive=FALSE;
        network.UseAutomaticMetric=FALSE;network.Metric=65;
        network.RouterDiscoveryBehavior=RouterDiscoveryDisabled;
        network.DadTransmits=0;
        if (SetIpInterfaceEntry(&network)!=NO_ERROR) return 5;
        InitializeUnicastIpAddressEntry(&local);
        local.InterfaceLuid=id;
        local.Address.Ipv4.sin_family=AF_INET;
        local.Address.Ipv4.sin_addr.S_un.S_addr=htonl(me);
        local.OnLinkPrefixLength=32;
        local.DadState=IpDadStatePreferred;
        local.PrefixOrigin=IpPrefixOriginManual;
        local.SuffixOrigin=IpSuffixOriginManual;
        if (CreateUnicastIpAddressEntry(&local)!=NO_ERROR) return 6;
        addressAdded=true;
        auto result=change(remote,true);
        if (result!=0) return result;
        session=start(adapter,0x40000);
        if (!session || !event(session)) return 8;
        return 0;
    }
};
}
extern "C" unsigned cn_open(const wchar_t *path, uint32_t me, uint32_t remote, unsigned mtu,Adapter **out) {
    auto a=std::make_unique<Adapter>();
    auto error=a->configure(path,me,remote,mtu);
    if (!error) *out=a.release();
    return error;
}
extern "C" void cn_stop(Adapter *a){SetEvent(a->stopped);}
extern "C" unsigned cn_peer(Adapter *a,uint32_t peer,unsigned add){return a->change(peer,add!=0);}
extern "C" void cn_close(Adapter *a){delete a;}
extern "C" int cn_read(Adapter *a,uint8_t *buffer,unsigned size){
    HANDLE events[]={a->stopped,a->event(a->session)};
    for (;;) {
        DWORD len=0;
        BYTE *packet=a->receive(a->session,&len);
        if (packet) {
            const bool good=len>=20 && len<=size && (packet[0]>>4)==4;
            if (good) std::memcpy(buffer,packet,len);
            a->release(a->session,packet);
            if (good) return int(len);
            if (WaitForSingleObject(a->stopped,0)==WAIT_OBJECT_0) return 0;
            continue;
        }
        if (GetLastError()!=ERROR_NO_MORE_ITEMS) return -1;
        if (WaitForMultipleObjects(2,events,FALSE,INFINITE)!=WAIT_OBJECT_0+1) return 0;
    }
}
extern "C" int cn_write(Adapter *a,const uint8_t *data,unsigned len){
    BYTE* packet=a->allocate(a->session,len);
    if (!packet) return GetLastError()==ERROR_BUFFER_OVERFLOW ? 0 : -1;
    std::memcpy(packet,data,len);
    a->send(a->session,packet);
    return 1;
}
