// The picker uses the ordinary Windows folder dialog, with no installer.
#define WIN32_LEAN_AND_MEAN
#define NOMINMAX
#include <Windows.h>
#include <shobjidl.h>
#include <wrl/client.h>
#include <cwchar>
using Microsoft::WRL::ComPtr;

extern "C" int cv_folder(HWND owner, const wchar_t *initial, wchar_t *dest, unsigned capacity)
{
    ComPtr<IFileOpenDialog> picker;
    if (FAILED(CoCreateInstance(CLSID_FileOpenDialog, nullptr, CLSCTX_INPROC_SERVER, IID_PPV_ARGS(&picker)))) return -1;
    FILEOPENDIALOGOPTIONS flags{};
    if (FAILED(picker->GetOptions(&flags)) || FAILED(picker->SetOptions(flags | FOS_PICKFOLDERS |
        FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST | FOS_DONTADDTORECENT | FOS_NOCHANGEDIR))) return -1;
    picker->SetTitle(L"选择数据保存位置");
    picker->SetOkButtonLabel(L"选择文件夹");
    ComPtr<IShellItem> location;
    if (*initial && SUCCEEDED(SHCreateItemFromParsingName(initial, nullptr, IID_PPV_ARGS(&location)))) {
        picker->SetFolder(location.Get());
    }
    const auto shown = picker->Show(owner);
    if (shown == HRESULT_FROM_WIN32(ERROR_CANCELLED)) return 0;
    ComPtr<IShellItem> selected;
    if (FAILED(shown) || FAILED(picker->GetResult(&selected))) return -1;
    PWSTR path = nullptr;
    if (FAILED(selected->GetDisplayName(SIGDN_FILESYSPATH, &path))) return -1;
    auto size = std::wcslen(path);
    if (size < capacity) std::wmemcpy(dest, path, size + 1);
    CoTaskMemFree(path);
    return size < capacity ? static_cast<int>(size) : -1;
}
