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

// Passive metadata for one specific physical interface. No ARP requests,
// neighbor enumeration, DNS lookup or changes to system routes.
namespace {
struct Segment {
    uint32_t index;
    uint8_t ip[4],gateway[4],dhcp[4],dns[4],mac[6],prefix,pad;
};
static_assert(sizeof(Segment)==28);
bool copy4(const SOCKET_ADDRESS& a,uint8_t* out){
    if(!a.lpSockaddr || a.lpSockaddr->sa_family!=AF_INET ||
        a.iSockaddrLength<int(sizeof(sockaddr_in)))return false;
    const auto& ip=reinterpret_cast<const sockaddr_in*>(a.lpSockaddr)->sin_addr;
    if(!ip.s_addr)return false;
    memcpy(out,&ip,4);
    return true;
}
SOCKADDR_INET inet4(const uint8_t* ip){
    SOCKADDR_INET a{};
    a.Ipv4.sin_family=AF_INET;
    memcpy(&a.Ipv4.sin_addr,ip,4);
    return a;
}
}
extern "C" int cn_segment(Segment* out) noexcept try {
    ULONG size=16384;
    std::vector<uint8_t> data(size);
    auto flags=GAA_FLAG_SKIP_MULTICAST|GAA_FLAG_SKIP_ANYCAST|GAA_FLAG_INCLUDE_GATEWAYS;
    auto entries=reinterpret_cast<IP_ADAPTER_ADDRESSES*>(data.data());
    auto r=GetAdaptersAddresses(AF_INET,flags,nullptr,entries,&size);
    if(r==ERROR_BUFFER_OVERFLOW && size<4*1024*1024){
        data.resize(size);
        entries=reinterpret_cast<IP_ADAPTER_ADDRESSES*>(data.data());
        r=GetAdaptersAddresses(AF_INET,flags,nullptr,entries,&size);
    }
    if(r!=NO_ERROR)return 0;
    for(auto p=entries;p;p=p->Next){
        if(p->IfIndex!=out->index || p->OperStatus!=IfOperStatusUp ||
           (p->IfType!=IF_TYPE_ETHERNET_CSMACD && p->IfType!=IF_TYPE_IEEE80211))continue;
        MIB_IF_ROW2 row{};row.InterfaceLuid=p->Luid;
        if(GetIfEntry2(&row)!=NO_ERROR || !row.InterfaceAndOperStatusFlags.HardwareInterface ||
           row.InterfaceAndOperStatusFlags.FilterInterface || row.TunnelType!=TUNNEL_TYPE_NONE)continue;
        for(auto addr=p->FirstUnicastAddress;addr;addr=addr->Next){
            uint8_t a[4]{};
            if(addr->DadState==IpDadStatePreferred && copy4(addr->Address,a) && !memcmp(a,out->ip,4)){
                out->prefix=addr->OnLinkPrefixLength;
                break;
            }
        }
        if(out->prefix==0||out->prefix>30)continue;
        for(auto g=p->FirstGatewayAddress;g;g=g->Next)if(copy4(g->Address,out->gateway))break;
        if(!out->gateway[0])continue;
        MIB_IPNET_ROW2 entry{};
        entry.InterfaceLuid=p->Luid;
        entry.Address=inet4(out->gateway);
        if(GetIpNetEntry2(&entry)==NO_ERROR && entry.PhysicalAddressLength==6 &&
           entry.State>=NlnsProbe && entry.State<=NlnsPermanent && !(entry.PhysicalAddress[0]&1))
            memcpy(out->mac,entry.PhysicalAddress,6);
        if(p->Dhcpv4Enabled)copy4(p->Dhcpv4Server,out->dhcp);
        for(auto d=p->FirstDnsServerAddress;d;d=d->Next)if(copy4(d->Address,out->dns))break;
        return 1;
    }
    return 0;
} catch (...){return 0;}

// Pin to the validated route and fail closed on a VPN route, a stale
// adapter, a changed next hop, or any other local IP on this PC.
extern "C" uint32_t cn_near_route(const uint8_t* local,const uint8_t* remote,
                                   const uint8_t* gateway,uint32_t index) noexcept {
    auto src=inet4(local),dst=inet4(remote);
    MIB_UNICASTIPADDRESS_TABLE* addresses=nullptr;
    if(GetUnicastIpAddressTable(AF_INET,&addresses)!=NO_ERROR)return 0;
    bool found=false,other=false;
    for(ULONG i=0;i<addresses->NumEntries;i++){
        auto& a=addresses->Table[i];
        if(!memcmp(&a.Address.Ipv4.sin_addr,remote,4))other=true;
        if(!memcmp(&a.Address.Ipv4.sin_addr,local,4)&&a.DadState==IpDadStatePreferred&&
               (!index || a.InterfaceIndex==index)){index=a.InterfaceIndex;found=true;}
    }
    FreeMibTable(addresses);
    if(!found||other||!index)return 0;
    MIB_IPFORWARD_ROW2 path{};
    SOCKADDR_INET best{};
    if(GetBestRoute2(nullptr,index,&src,&dst,0,&path,&best)!=NO_ERROR||path.Loopback||
       path.InterfaceIndex!=index||!path.ValidLifetime||memcmp(&best.Ipv4.sin_addr,local,4))return 0;
    if(path.NextHop.Ipv4.sin_addr.s_addr){
        if(!gateway||memcmp(&path.NextHop.Ipv4.sin_addr,gateway,4))return 0;
    }else if(!path.DestinationPrefix.PrefixLength)return 0;
    return index;
}
