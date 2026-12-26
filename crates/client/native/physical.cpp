#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <winsock2.h>
#include <windows.h>
#include <ws2tcpip.h>
#include <iphlpapi.h>
#include <netioapi.h>
#include <cstdint>
#include <cstring>
#include <vector>

namespace {
struct Plan{
    uint32_t index4, index6, wifi;
    uint8_t v4[4],v6[16];
};
// An IPv6 router advertisement can supply a usable default route even
// when GetAdaptersAddresses has not populated its gateway list yet.
struct DefaultRoutes {
    MIB_IPFORWARD_TABLE2 *table=nullptr;
    DefaultRoutes(){
        if(GetIpForwardTable2(AF_UNSPEC,&table)!=NO_ERROR)table=nullptr;
    }
    ~DefaultRoutes(){if(table)FreeMibTable(table);}
    uint64_t cost(const IP_ADAPTER_ADDRESSES& a,ADDRESS_FAMILY af,bool gateway,bool wifi) const {
        uint64_t extra=UINT64_MAX;
        if(table)for(ULONG i=0;i<table->NumEntries;++i){
            const auto& route=table->Table[i];
            if(route.InterfaceLuid.Value!=a.Luid.Value || route.DestinationPrefix.Prefix.si_family!=af ||
               route.DestinationPrefix.PrefixLength!=0 || !route.ValidLifetime || route.Loopback)continue;
            if(route.Metric<extra)extra=route.Metric;
        }
        if(extra==UINT64_MAX){
            if(!gateway)return UINT64_MAX;
            extra=table?0x100000000ULL:0;
        }
        const auto metric=af==AF_INET?a.Ipv4Metric:a.Ipv6Metric;
        return (extra+metric)*2+wifi;
    }
};
bool usable_source(const IP_ADAPTER_ADDRESSES& a,const SOCKADDR* addr){
    MIB_UNICASTIPADDRESS_ROW row{};
    InitializeUnicastIpAddressEntry(&row);
    row.InterfaceLuid=a.Luid;
    if(addr->sa_family==AF_INET)
        row.Address.Ipv4=*reinterpret_cast<const sockaddr_in*>(addr);
    else
        row.Address.Ipv6=*reinterpret_cast<const sockaddr_in6*>(addr);
    return GetUnicastIpAddressEntry(&row)==NO_ERROR && !row.SkipAsSource &&
           row.DadState==IpDadStatePreferred && row.ValidLifetime && row.PreferredLifetime;
}
}
extern "C" void cn_physical(Plan *plan){
    *plan={};
    ULONG bytes=16384;
    std::vector<uint8_t> list(bytes);
    auto flags=GAA_FLAG_SKIP_MULTICAST|GAA_FLAG_SKIP_DNS_SERVER|GAA_FLAG_SKIP_ANYCAST|GAA_FLAG_INCLUDE_GATEWAYS;
    auto entries=reinterpret_cast<IP_ADAPTER_ADDRESSES*>(list.data());
    auto result=GetAdaptersAddresses(AF_UNSPEC,flags,nullptr,entries,&bytes);
    if(result==ERROR_BUFFER_OVERFLOW && bytes<4*1024*1024) {
        list.resize(bytes);
        entries=reinterpret_cast<IP_ADAPTER_ADDRESSES*>(list.data());
        result=GetAdaptersAddresses(AF_UNSPEC,flags,nullptr,entries,&bytes);
    }
    if(result!=NO_ERROR) return;
    const DefaultRoutes routes;
    uint64_t best4=UINT64_MAX,best6=UINT64_MAX;
    for(auto p=entries;p;p=p->Next){
        if(p->OperStatus!=IfOperStatusUp || (p->IfType!=IF_TYPE_ETHERNET_CSMACD && p->IfType!=IF_TYPE_IEEE80211))continue;
        MIB_IF_ROW2 row{};
        row.InterfaceLuid=p->Luid;
        if(GetIfEntry2(&row)!=NO_ERROR || !row.InterfaceAndOperStatusFlags.HardwareInterface ||
           row.InterfaceAndOperStatusFlags.FilterInterface || row.MediaConnectState==MediaConnectStateDisconnected ||
           row.TunnelType!=TUNNEL_TYPE_NONE)continue;
        bool gateway4=false,gateway6=false;
        for(auto entry=p->FirstGatewayAddress;entry;entry=entry->Next){
            auto s=entry->Address.lpSockaddr;
            if(!s)continue;
            if(s->sa_family==AF_INET && reinterpret_cast<sockaddr_in*>(s)->sin_addr.s_addr)gateway4=true;
            if(s->sa_family==AF_INET6)gateway6=true;
        }
        const bool wifi=p->IfType==IF_TYPE_IEEE80211;
        const auto rank4=routes.cost(*p,AF_INET,gateway4,wifi);
        const auto rank6=routes.cost(*p,AF_INET6,gateway6,wifi);
        for(auto unicast=p->FirstUnicastAddress;unicast;unicast=unicast->Next){
            auto s=unicast->Address.lpSockaddr;
            if(!s||unicast->DadState!=IpDadStatePreferred||!unicast->ValidLifetime)continue;
            if(s->sa_family==AF_INET && p->IfIndex && rank4<best4 && usable_source(*p,s)){
                auto ip=reinterpret_cast<sockaddr_in*>(s)->sin_addr;
                if(!ip.s_addr||ip.S_un.S_un_b.s_b1==127||((ntohl(ip.s_addr)>>16)==0xa9fe))continue;
                best4=rank4;plan->index4=p->IfIndex;plan->wifi=wifi;
                memcpy(plan->v4,&ip,4);
            }else if(s->sa_family==AF_INET6 && p->Ipv6IfIndex && rank6<best6 && usable_source(*p,s)){
                auto ip=reinterpret_cast<sockaddr_in6*>(s)->sin6_addr;
                if((ip.u.Byte[0]&0xe0)!=0x20)continue;
                best6=rank6;plan->index6=p->Ipv6IfIndex;
                if(!plan->index4)plan->wifi=wifi;
                memcpy(plan->v6,&ip,16);
            }
        }
    }
}
