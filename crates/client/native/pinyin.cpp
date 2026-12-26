// A chat-local projection of the installed Windows Chinese dictionary.
// No TSF document, system candidate popup, input language change or network.
// All calls, including destruction, are on one temporary MTA worker.
#include <winrt/Windows.Foundation.h>
#include <winrt/Windows.Foundation.Collections.h>
#include <winrt/Windows.Data.Text.h>
#include <algorithm>
#include <memory>
#include <cstdint>

namespace {
using Generator=winrt::Windows::Data::Text::TextConversionGenerator;
struct Apartment {
    Apartment(){winrt::init_apartment(winrt::apartment_type::multi_threaded);}
    ~Apartment(){winrt::uninit_apartment();}
};
struct Dictionary {
    Apartment apartment;
    Generator pinyin{L"zh-CN"};
};
}
extern "C" void* cv_pinyin_open() noexcept {
    try {
        auto d=std::make_unique<Dictionary>();
        if(d->pinyin.LanguageAvailableButNotInstalled() || d->pinyin.ResolvedLanguage().empty())return nullptr;
        return d.release();
    } catch(...) { return nullptr; }
}
extern "C" void cv_pinyin_close(void* p) noexcept {delete static_cast<Dictionary*>(p);}
extern "C" unsigned cv_pinyin_lookup(void* p,const wchar_t* roman,unsigned len,
                                      wchar_t* output,unsigned stride,unsigned capacity) noexcept {
    if(!p || !roman || !len || len>64 || !output || stride<2 || stride>128 || !capacity || capacity>32)return 0;
    try {
        auto task=static_cast<Dictionary*>(p)->pinyin.GetCandidatesAsync(winrt::hstring(roman,len),capacity);
        auto candidates=task.get();
        unsigned n=0;
        for(auto item:candidates){
            if(n>=capacity)break;
            if(item.empty() || item.size()>=stride)continue;
            auto dst=output+stride*n++;
            std::copy(item.begin(),item.end(),dst);
            dst[item.size()]=0;
        }
        return n;
    } catch(...) {return 0;}
}
