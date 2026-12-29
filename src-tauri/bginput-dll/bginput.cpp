#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <tlhelp32.h>
#include <shlwapi.h>

#pragma comment(lib, "user32.lib")
#pragma comment(lib, "kernel32.lib")

// ───────────────────────────── shared state ─────────────────────────────

static volatile LONG g_enabled = 1;
static UINT g_ctrlMsg = 0;

static HWND volatile g_gameHwnd = NULL;
static WNDPROC volatile g_origWndProc = NULL;
static BOOL volatile g_isUnicode = TRUE;

static volatile LONG g_inSyntheticClick = 0;
static volatile ULONGLONG g_syntheticUntilTick = 0;
static volatile LONG g_pulseKey = 0;          // VK_LBUTTON or VK_RETURN
static volatile LONG g_pulseEdgeConsumed = 0; // ensures 0x0001 transition bit fires once per click
static volatile LONG g_diBufferedPhase = 0;   // 0=idle, 1=button down, 2=button up
static volatile LONG g_diSeq = 1;
static POINT g_syntheticClientPt = { 0, 0 };
static volatile LONG g_hasSyntheticPt = 0;

static volatile LONG g_diHooked = 0;

// ───────────────────────────── Win32 API typedefs ─────────────────────────────

typedef HWND(WINAPI* PFN_GetForegroundWindow)(void);
typedef HWND(WINAPI* PFN_GetActiveWindow)(void);
typedef HWND(WINAPI* PFN_GetFocus)(void);
typedef SHORT(WINAPI* PFN_GetAsyncKeyState)(int);
typedef SHORT(WINAPI* PFN_GetKeyState)(int);
typedef BOOL(WINAPI* PFN_GetKeyboardState)(PBYTE);
typedef BOOL(WINAPI* PFN_GetCursorPos)(LPPOINT);
typedef HWND(WINAPI* PFN_WindowFromPoint)(POINT);
typedef UINT(WINAPI* PFN_GetRawInputData)(HRAWINPUT, UINT, LPVOID, PUINT, UINT);

static PFN_GetForegroundWindow Real_GetForegroundWindow = GetForegroundWindow;
static PFN_GetActiveWindow     Real_GetActiveWindow     = GetActiveWindow;
static PFN_GetFocus            Real_GetFocus            = GetFocus;
static PFN_GetAsyncKeyState    Real_GetAsyncKeyState    = GetAsyncKeyState;
static PFN_GetKeyState         Real_GetKeyState         = GetKeyState;
static PFN_GetKeyboardState    Real_GetKeyboardState    = GetKeyboardState;
static PFN_GetCursorPos        Real_GetCursorPos        = GetCursorPos;
static PFN_WindowFromPoint     Real_WindowFromPoint     = WindowFromPoint;
static PFN_GetRawInputData     Real_GetRawInputData     = GetRawInputData;

// ───────────────────────────── helpers ─────────────────────────────

static BOOL IsEnabled() {
    return InterlockedCompareExchange(&g_enabled, 0, 0) != 0;
}

static BOOL IsSameProcessWindow(HWND hwnd) {
    if (!hwnd || !IsWindow(hwnd)) return FALSE;
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    return pid == GetCurrentProcessId();
}

static BOOL IsGameTrulyForeground() {
    HWND fg = Real_GetForegroundWindow();
    if (!fg) return FALSE;
    HWND game = g_gameHwnd;
    if (fg == game) return TRUE;
    return IsSameProcessWindow(fg);
}

static BOOL IsSyntheticPulseActive() {
    if (InterlockedCompareExchange(&g_inSyntheticClick, 0, 0) > 0) {
        return TRUE;
    }
    return GetTickCount64() < g_syntheticUntilTick;
}

static POINT GetSafeClientPoint(HWND hwnd) {
    if (InterlockedCompareExchange(&g_hasSyntheticPt, 0, 0) != 0) {
        return g_syntheticClientPt;
    }
    RECT cr = { 0, 0, 0, 0 };
    if (hwnd && IsWindow(hwnd) && GetClientRect(hwnd, &cr)) {
        int w = cr.right - cr.left;
        int h = cr.bottom - cr.top;
        if (w > 20 && h > 20) {
            POINT pt = { w / 2, h / 3 };
            return pt;
        }
    }
    POINT fallback = { 375, 250 };
    return fallback;
}

static LRESULT CallOrigWndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    WNDPROC orig = g_origWndProc;
    if (g_isUnicode) {
        return orig ? CallWindowProcW(orig, hwnd, msg, wParam, lParam)
                    : DefWindowProcW(hwnd, msg, wParam, lParam);
    } else {
        return orig ? CallWindowProcA(orig, hwnd, msg, wParam, lParam)
                    : DefWindowProcA(hwnd, msg, wParam, lParam);
    }
}

// ───────────────────────────── user32 hooks ─────────────────────────────

static HWND WINAPI Hook_GetForegroundWindow(void) {
    HWND game = g_gameHwnd;
    if (IsEnabled() && game && IsWindow(game)) {
        return game;
    }
    return Real_GetForegroundWindow();
}

static HWND WINAPI Hook_GetActiveWindow(void) {
    HWND game = g_gameHwnd;
    if (IsEnabled() && game && IsWindow(game)) {
        return game;
    }
    return Real_GetActiveWindow();
}

static HWND WINAPI Hook_GetFocus(void) {
    HWND game = g_gameHwnd;
    if (IsEnabled() && game && IsWindow(game)) {
        return game;
    }
    return Real_GetFocus();
}

static SHORT WINAPI Hook_GetAsyncKeyState(int vKey) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_GetAsyncKeyState(vKey);
    }
    if (IsSyntheticPulseActive() && vKey != 0 && vKey == InterlockedCompareExchange(&g_pulseKey, 0, 0)) {
        // Fire the 0x0001 "pressed since last poll" edge bit once per synthetic click so
        // 60 FPS polling engines do not advance multiple lines on one click.
        if (InterlockedExchange(&g_pulseEdgeConsumed, 1) == 0) {
            return (SHORT)0x8001;
        }
        return (SHORT)0x8000;
    }
    return 0;
}

static SHORT WINAPI Hook_GetKeyState(int vKey) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_GetKeyState(vKey);
    }
    if (IsSyntheticPulseActive() && vKey != 0 && vKey == InterlockedCompareExchange(&g_pulseKey, 0, 0)) {
        return (SHORT)0x8000;
    }
    // Block mouse buttons AND keyboard keys in background so typing in Chrome/Anki never leaks
    if (vKey == VK_LBUTTON || vKey == VK_RBUTTON || vKey == VK_MBUTTON ||
        vKey == VK_XBUTTON1 || vKey == VK_XBUTTON2 || vKey >= 0x08) {
        return 0;
    }
    return Real_GetKeyState(vKey);
}

static BOOL WINAPI Hook_GetKeyboardState(PBYTE lpKeyState) {
    if (!lpKeyState) return FALSE;
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_GetKeyboardState(lpKeyState);
    }
    ZeroMemory(lpKeyState, 256);
    if (IsSyntheticPulseActive()) {
        LONG vk = InterlockedCompareExchange(&g_pulseKey, 0, 0);
        if (vk > 0 && vk < 256) {
            lpKeyState[vk] = 0x80;
        }
    }
    return TRUE;
}

static BOOL WINAPI Hook_GetCursorPos(LPPOINT lpPoint) {
    if (!lpPoint) return FALSE;
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_GetCursorPos(lpPoint);
    }
    POINT pt = GetSafeClientPoint(game);
    ClientToScreen(game, &pt);
    *lpPoint = pt;
    return TRUE;
}

static HWND WINAPI Hook_WindowFromPoint(POINT pt) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_WindowFromPoint(pt);
    }
    return game;
}

static UINT WINAPI Hook_GetRawInputData(
    HRAWINPUT hRawInput,
    UINT uiCommand,
    LPVOID pData,
    PUINT pcbSize,
    UINT cbSizeHeader
) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return Real_GetRawInputData(hRawInput, uiCommand, pData, pcbSize, cbSizeHeader);
    }
    if (!pData && pcbSize) {
        *pcbSize = 0;
        return 0;
    }
    if (pData && pcbSize && *pcbSize > 0) {
        ZeroMemory(pData, *pcbSize);
    }
    return 0;
}

// ───────────────────────────── DirectInput8 COM vtable hook ─────────────────────────────

// Minimal GUIDs & COM signatures so we have zero dependency on the legacy DirectX SDK.
static const GUID KIROKU_IID_IDirectInput8A = {
    0xBF798030, 0x483A, 0x4DA2, { 0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00 }
};
static const GUID KIROKU_IID_IDirectInput8W = {
    0xBF798031, 0x483A, 0x4DA2, { 0xAA, 0x99, 0x5D, 0x64, 0xED, 0x36, 0x97, 0x00 }
};
static const GUID KIROKU_GUID_SysMouse = {
    0x6F1D2B60, 0xD5A0, 0x11CF, { 0xBF, 0xC7, 0x44, 0x45, 0x53, 0x54, 0x00, 0x00 }
};

struct KirokuDiDevCaps {
    DWORD dwSize;
    DWORD dwFlags;
    DWORD dwDevType;
    DWORD dwAxes;
    DWORD dwButtons;
    DWORD dwPOVs;
    DWORD dwFFSamplePeriod;
    DWORD dwFFMinTimeResolution;
    DWORD dwFirmwareRevision;
    DWORD dwHardwareRevision;
    DWORD dwFFDriverVersion;
};

typedef HRESULT(WINAPI* PFN_DirectInput8Create)(HINSTANCE, DWORD, REFIID, LPVOID*, void*);
typedef ULONG(WINAPI* PFN_COM_Release)(void*);
typedef HRESULT(WINAPI* PFN_DI8_CreateDevice)(void*, REFGUID, void**, void*);
typedef HRESULT(WINAPI* PFN_DIDev_GetCapabilities)(void*, KirokuDiDevCaps*);
typedef HRESULT(WINAPI* PFN_DIDev_Acquire)(void*);
typedef HRESULT(WINAPI* PFN_DIDev_GetDeviceState)(void*, DWORD, LPVOID);
typedef HRESULT(WINAPI* PFN_DIDev_GetDeviceData)(void*, DWORD, LPVOID, LPDWORD, DWORD);

static PFN_DIDev_Acquire        Real_DI_W_Acquire        = NULL;
static PFN_DIDev_GetDeviceState Real_DI_W_GetDeviceState = NULL;
static PFN_DIDev_GetDeviceData  Real_DI_W_GetDeviceData  = NULL;

static PFN_DIDev_Acquire        Real_DI_A_Acquire        = NULL;
static PFN_DIDev_GetDeviceState Real_DI_A_GetDeviceState = NULL;
static PFN_DIDev_GetDeviceData  Real_DI_A_GetDeviceData  = NULL;

// Device-kind cache (0=unknown, 1=mouse, 2=keyboard, 3=other) so GetDeviceData never
// injects DIMOFS_BUTTON0 (0x0C) into a buffered keyboard device (where 0x0C is DIK_MINUS).
enum { DI_KIND_UNKNOWN = 0, DI_KIND_MOUSE = 1, DI_KIND_KEYBOARD = 2, DI_KIND_OTHER = 3 };
struct DiDevCacheEntry {
    void* dev;
    int kind;
};
static SRWLOCK g_diCacheLock = SRWLOCK_INIT;
static DiDevCacheEntry g_diCache[16] = {};
static int g_diCacheCount = 0;

static int GetDiDeviceKind(void* pThis) {
    if (!pThis) return DI_KIND_OTHER;

    AcquireSRWLockShared(&g_diCacheLock);
    for (int i = 0; i < g_diCacheCount; ++i) {
        if (g_diCache[i].dev == pThis) {
            int k = g_diCache[i].kind;
            ReleaseSRWLockShared(&g_diCacheLock);
            return k;
        }
    }
    ReleaseSRWLockShared(&g_diCacheLock);

    int detected = DI_KIND_OTHER;
    __try {
        void** vtbl = *(void***)pThis;
        PFN_DIDev_GetCapabilities fnCaps = (PFN_DIDev_GetCapabilities)vtbl[3];
        KirokuDiDevCaps caps = {};
        caps.dwSize = sizeof(KirokuDiDevCaps);
        if (SUCCEEDED(fnCaps(pThis, &caps))) {
            BYTE baseType = (BYTE)(caps.dwDevType & 0xFF);
            if (baseType == 0x12) {        // DI8DEVTYPE_MOUSE
                detected = DI_KIND_MOUSE;
            } else if (baseType == 0x13) { // DI8DEVTYPE_KEYBOARD
                detected = DI_KIND_KEYBOARD;
            }
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        detected = DI_KIND_OTHER;
    }

    AcquireSRWLockExclusive(&g_diCacheLock);
    int slot = -1;
    for (int i = 0; i < g_diCacheCount; ++i) {
        if (g_diCache[i].dev == pThis) {
            slot = i;
            break;
        }
    }
    if (slot >= 0) {
        g_diCache[slot].kind = detected;
    } else if (g_diCacheCount < 16) {
        g_diCache[g_diCacheCount].dev = pThis;
        g_diCache[g_diCacheCount].kind = detected;
        g_diCacheCount++;
    } else {
        g_diCache[0].dev = pThis;
        g_diCache[0].kind = detected;
    }
    ReleaseSRWLockExclusive(&g_diCacheLock);
    return detected;
}

static HRESULT Handle_DI_Acquire(void* pThis, PFN_DIDev_Acquire realFn) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return realFn(pThis);
    }
    return S_OK;
}

static HRESULT Handle_DI_GetDeviceState(
    void* pThis,
    DWORD cbData,
    LPVOID lpvData,
    PFN_DIDev_GetDeviceState realFn
) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return realFn(pThis, cbData, lpvData);
    }
    if (lpvData && cbData > 0) {
        ZeroMemory(lpvData, cbData);
        if (IsSyntheticPulseActive()) {
            LONG vk = InterlockedCompareExchange(&g_pulseKey, 0, 0);
            // DIMOUSESTATE (16 bytes) or DIMOUSESTATE2 (20 bytes): rgbButtons[0] is at byte offset 12
            if ((cbData == 16 || cbData == 20) && vk == VK_LBUTTON) {
                ((BYTE*)lpvData)[12] = 0x80;
            } else if (cbData == 256 && vk == VK_RETURN) {
                // DIK_RETURN = 0x1C in 256-byte DirectInput keyboard buffer
                ((BYTE*)lpvData)[0x1C] = 0x80;
            }
        }
    }
    return S_OK;
}

static HRESULT Handle_DI_GetDeviceData(
    void* pThis,
    DWORD cbObjectData,
    LPVOID rgdod,
    LPDWORD pdwInOut,
    DWORD dwFlags,
    PFN_DIDev_GetDeviceData realFn
) {
    HWND game = g_gameHwnd;
    if (!IsEnabled() || IsGameTrulyForeground() || !game || !IsWindow(game)) {
        return realFn(pThis, cbObjectData, rgdod, pdwInOut, dwFlags);
    }
    if (!pdwInOut) return S_OK;

    int kind = GetDiDeviceKind(pThis);
    if (kind == DI_KIND_MOUSE) {
        LONG phase = InterlockedCompareExchange(&g_diBufferedPhase, 0, 0);
        if ((phase == 1 || phase == 2) && rgdod && cbObjectData >= 16 && *pdwInOut >= 1) {
            ZeroMemory(rgdod, cbObjectData);
            DWORD* fields = (DWORD*)rgdod;
            fields[0] = 12; // DIMOFS_BUTTON0
            fields[1] = (phase == 1) ? 0x80 : 0x00;
            fields[2] = GetTickCount();
            fields[3] = (DWORD)InterlockedIncrement(&g_diSeq);
            if ((dwFlags & 1) == 0) { // not DIGDD_PEEK
                InterlockedCompareExchange(&g_diBufferedPhase, (phase == 1) ? 2 : 0, phase);
            }
            *pdwInOut = 1;
            return S_OK;
        }
    }

    *pdwInOut = 0;
    return S_OK;
}

static HRESULT WINAPI Hook_DI_W_Acquire(void* pThis) {
    return Handle_DI_Acquire(pThis, Real_DI_W_Acquire);
}
static HRESULT WINAPI Hook_DI_W_GetDeviceState(void* pThis, DWORD cbData, LPVOID lpvData) {
    return Handle_DI_GetDeviceState(pThis, cbData, lpvData, Real_DI_W_GetDeviceState);
}
static HRESULT WINAPI Hook_DI_W_GetDeviceData(
    void* pThis, DWORD cbObjectData, LPVOID rgdod, LPDWORD pdwInOut, DWORD dwFlags
) {
    return Handle_DI_GetDeviceData(pThis, cbObjectData, rgdod, pdwInOut, dwFlags, Real_DI_W_GetDeviceData);
}

static HRESULT WINAPI Hook_DI_A_Acquire(void* pThis) {
    return Handle_DI_Acquire(pThis, Real_DI_A_Acquire);
}
static HRESULT WINAPI Hook_DI_A_GetDeviceState(void* pThis, DWORD cbData, LPVOID lpvData) {
    return Handle_DI_GetDeviceState(pThis, cbData, lpvData, Real_DI_A_GetDeviceState);
}
static HRESULT WINAPI Hook_DI_A_GetDeviceData(
    void* pThis, DWORD cbObjectData, LPVOID rgdod, LPDWORD pdwInOut, DWORD dwFlags
) {
    return Handle_DI_GetDeviceData(pThis, cbObjectData, rgdod, pdwInOut, dwFlags, Real_DI_A_GetDeviceData);
}

static BOOL HookDirectInputInterface(
    PFN_DirectInput8Create pCreate,
    REFGUID iid,
    PFN_DIDev_Acquire* outRealAcquire,
    PFN_DIDev_GetDeviceState* outRealState,
    PFN_DIDev_GetDeviceData* outRealData,
    PFN_DIDev_Acquire hookAcquire,
    PFN_DIDev_GetDeviceState hookState,
    PFN_DIDev_GetDeviceData hookData
) {
    BOOL hooked = FALSE;
    __try {
        void* pDI = NULL;
        HRESULT hr = pCreate(GetModuleHandleW(NULL), 0x0800, iid, &pDI, NULL);
        if (FAILED(hr) || !pDI) return FALSE;

        void** diVtbl = *(void***)pDI;
        PFN_DI8_CreateDevice fnCreateDev = (PFN_DI8_CreateDevice)diVtbl[3];
        PFN_COM_Release fnReleaseDI = (PFN_COM_Release)diVtbl[2];

        void* pDev = NULL;
        hr = fnCreateDev(pDI, KIROKU_GUID_SysMouse, &pDev, NULL);
        if (SUCCEEDED(hr) && pDev) {
            void** devVtbl = *(void***)pDev;
            PFN_COM_Release fnReleaseDev = (PFN_COM_Release)devVtbl[2];

            DWORD oldProt = 0;
            if (VirtualProtect(&devVtbl[7], sizeof(void*) * 4, PAGE_EXECUTE_READWRITE, &oldProt)) {
                if (devVtbl[7] != (void*)Hook_DI_W_Acquire && devVtbl[7] != (void*)Hook_DI_A_Acquire) {
                    *outRealAcquire = (PFN_DIDev_Acquire)devVtbl[7];
                    devVtbl[7] = (void*)hookAcquire;
                }
                if (devVtbl[9] != (void*)Hook_DI_W_GetDeviceState && devVtbl[9] != (void*)Hook_DI_A_GetDeviceState) {
                    *outRealState = (PFN_DIDev_GetDeviceState)devVtbl[9];
                    devVtbl[9] = (void*)hookState;
                }
                if (devVtbl[10] != (void*)Hook_DI_W_GetDeviceData && devVtbl[10] != (void*)Hook_DI_A_GetDeviceData) {
                    *outRealData = (PFN_DIDev_GetDeviceData)devVtbl[10];
                    devVtbl[10] = (void*)hookData;
                }
                VirtualProtect(&devVtbl[7], sizeof(void*) * 4, oldProt, &oldProt);
                hooked = TRUE;
            }
            fnReleaseDev(pDev);
        }
        fnReleaseDI(pDI);
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        hooked = FALSE;
    }
    return hooked;
}

static void TryHookDirectInput8() {
    if (InterlockedCompareExchange(&g_diHooked, 0, 0) != 0) return;

    HMODULE hDI = GetModuleHandleW(L"dinput8.dll");
    if (!hDI) return;

    PFN_DirectInput8Create pCreate =
        (PFN_DirectInput8Create)GetProcAddress(hDI, "DirectInput8Create");
    if (!pCreate) return;

    BOOL okW = HookDirectInputInterface(
        pCreate, KIROKU_IID_IDirectInput8W,
        &Real_DI_W_Acquire, &Real_DI_W_GetDeviceState, &Real_DI_W_GetDeviceData,
        Hook_DI_W_Acquire, Hook_DI_W_GetDeviceState, Hook_DI_W_GetDeviceData
    );
    BOOL okA = HookDirectInputInterface(
        pCreate, KIROKU_IID_IDirectInput8A,
        &Real_DI_A_Acquire, &Real_DI_A_GetDeviceState, &Real_DI_A_GetDeviceData,
        Hook_DI_A_Acquire, Hook_DI_A_GetDeviceState, Hook_DI_A_GetDeviceData
    );

    if (okW || okA) {
        InterlockedExchange(&g_diHooked, 1);
    }
}

// ───────────────────────────── WndProc subclass ─────────────────────────────

static LRESULT CALLBACK SubclassWndProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    if (g_ctrlMsg != 0 && msg == g_ctrlMsg) {
        LONG prev = InterlockedExchange(&g_enabled, wParam ? 1 : 0);
        if (wParam && !prev) {
            if (g_isUnicode) {
                PostMessageW(hwnd, WM_ACTIVATEAPP, TRUE, 0);
                PostMessageW(hwnd, WM_ACTIVATE, WA_ACTIVE, 0);
                PostMessageW(hwnd, WM_SETFOCUS, 0, 0);
            } else {
                PostMessageA(hwnd, WM_ACTIVATEAPP, TRUE, 0);
                PostMessageA(hwnd, WM_ACTIVATE, WA_ACTIVE, 0);
                PostMessageA(hwnd, WM_SETFOCUS, 0, 0);
            }
        }
        return 0;
    }

    if (!IsEnabled()) {
        return CallOrigWndProc(hwnd, msg, wParam, lParam);
    }

    switch (msg) {
        case WM_ACTIVATE:
            if (LOWORD(wParam) == WA_INACTIVE) {
                // Allow deactivation when switching to a modal dialog owned by the same game PID
                if (!IsSameProcessWindow((HWND)lParam)) {
                    return 0;
                }
            }
            break;
        case WM_ACTIVATEAPP:
            if (wParam == FALSE) {
                return 0;
            }
            break;
        case WM_KILLFOCUS:
            if (!IsSameProcessWindow((HWND)wParam)) {
                return 0;
            }
            break;
        case WM_INPUT:
        case WM_MOUSELEAVE:
        case WM_NCMOUSELEAVE:
        case WM_CAPTURECHANGED:
            if (!IsGameTrulyForeground()) {
                return 0;
            }
            break;
        case WM_LBUTTONDOWN:
            if (!IsGameTrulyForeground()) {
                int x = (int)(short)LOWORD(lParam);
                int y = (int)(short)HIWORD(lParam);
                if (x > 0 && y > 0) {
                    g_syntheticClientPt.x = x;
                    g_syntheticClientPt.y = y;
                    InterlockedExchange(&g_hasSyntheticPt, 1);
                }
                CallOrigWndProc(hwnd, WM_MOUSEMOVE, 0, lParam);
                InterlockedExchange(&g_pulseKey, VK_LBUTTON);
                InterlockedExchange(&g_pulseEdgeConsumed, 0);
                InterlockedExchange(&g_diBufferedPhase, 1);
                g_syntheticUntilTick = GetTickCount64() + 80;
                InterlockedIncrement(&g_inSyntheticClick);
                LRESULT res = CallOrigWndProc(hwnd, msg, wParam, lParam);
                InterlockedDecrement(&g_inSyntheticClick);
                return res;
            }
            break;
        case WM_LBUTTONUP:
            if (!IsGameTrulyForeground()) {
                int x = (int)(short)LOWORD(lParam);
                int y = (int)(short)HIWORD(lParam);
                if (x > 0 && y > 0) {
                    g_syntheticClientPt.x = x;
                    g_syntheticClientPt.y = y;
                    InterlockedExchange(&g_hasSyntheticPt, 1);
                }
                // Release synthetic pulse cleanly so key-state queries report UP during/after WM_LBUTTONUP
                g_syntheticUntilTick = 0;
                InterlockedExchange(&g_pulseKey, 0);
                return CallOrigWndProc(hwnd, msg, wParam, lParam);
            }
            break;
        case WM_KEYDOWN:
        case WM_KEYUP:
        case WM_CHAR:
            if (!IsGameTrulyForeground()) {
                if (msg == WM_KEYDOWN && wParam == VK_RETURN) {
                    InterlockedExchange(&g_pulseKey, VK_RETURN);
                    InterlockedExchange(&g_pulseEdgeConsumed, 0);
                    g_syntheticUntilTick = GetTickCount64() + 65;
                }
                InterlockedIncrement(&g_inSyntheticClick);
                LRESULT res = CallOrigWndProc(hwnd, msg, wParam, lParam);
                InterlockedDecrement(&g_inSyntheticClick);
                return res;
            }
            break;
    }
    return CallOrigWndProc(hwnd, msg, wParam, lParam);
}

// ───────────────────────────── safe IAT patching ─────────────────────────────

static BOOL ShouldSkipModule(HMODULE hMod, HMODULE selfMod) {
    if (!hMod || hMod == selfMod) return TRUE;

    wchar_t path[MAX_PATH] = { 0 };
    DWORD len = GetModuleFileNameW(hMod, path, MAX_PATH);
    if (len == 0) return TRUE;

    // Lowercase copy for case-insensitive matching
    wchar_t lower[MAX_PATH] = { 0 };
    for (DWORD i = 0; i < len && i + 1 < MAX_PATH; ++i) {
        wchar_t c = path[i];
        lower[i] = (c >= L'A' && c <= L'Z') ? (wchar_t)(c + 32) : c;
    }

    // Never touch Windows system / DirectX / IME DLLs or LunaHook DLLs
    if (wcsstr(lower, L"\\windows\\system32\\") != NULL) return TRUE;
    if (wcsstr(lower, L"\\windows\\syswow64\\") != NULL) return TRUE;
    if (wcsstr(lower, L"\\windows\\winsxs\\") != NULL) return TRUE;
    if (wcsstr(lower, L"\\lunahook") != NULL) return TRUE;
    if (wcsstr(lower, L"kiroku_bginput") != NULL) return TRUE;

    return FALSE;
}

static void PatchModuleIAT(HMODULE hMod) {
    if (!hMod) return;
    __try {
        BYTE* base = (BYTE*)hMod;
        IMAGE_DOS_HEADER* dos = (IMAGE_DOS_HEADER*)base;
        if (dos->e_magic != IMAGE_DOS_SIGNATURE) return;
        IMAGE_NT_HEADERS* nt = (IMAGE_NT_HEADERS*)(base + dos->e_lfanew);
        if (nt->Signature != IMAGE_NT_SIGNATURE) return;

        IMAGE_DATA_DIRECTORY importDir = nt->OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT];
        if (!importDir.VirtualAddress || !importDir.Size) return;

        IMAGE_IMPORT_DESCRIPTOR* desc = (IMAGE_IMPORT_DESCRIPTOR*)(base + importDir.VirtualAddress);
        for (; desc->Name; ++desc) {
            const char* modName = (const char*)(base + desc->Name);
            if (lstrcmpiA(modName, "user32.dll") != 0) continue;

            IMAGE_THUNK_DATA* iatThunk = (IMAGE_THUNK_DATA*)(base + desc->FirstThunk);
            if (!iatThunk) continue;

            for (; iatThunk->u1.Function; ++iatThunk) {
                void* funcPtr = (void*)iatThunk->u1.Function;
                void* replacement = NULL;

                if (funcPtr == (void*)Real_GetForegroundWindow) {
                    replacement = (void*)Hook_GetForegroundWindow;
                } else if (funcPtr == (void*)Real_GetActiveWindow) {
                    replacement = (void*)Hook_GetActiveWindow;
                } else if (funcPtr == (void*)Real_GetFocus) {
                    replacement = (void*)Hook_GetFocus;
                } else if (funcPtr == (void*)Real_GetAsyncKeyState) {
                    replacement = (void*)Hook_GetAsyncKeyState;
                } else if (funcPtr == (void*)Real_GetKeyState) {
                    replacement = (void*)Hook_GetKeyState;
                } else if (funcPtr == (void*)Real_GetKeyboardState) {
                    replacement = (void*)Hook_GetKeyboardState;
                } else if (funcPtr == (void*)Real_GetCursorPos) {
                    replacement = (void*)Hook_GetCursorPos;
                } else if (funcPtr == (void*)Real_WindowFromPoint) {
                    replacement = (void*)Hook_WindowFromPoint;
                } else if (funcPtr == (void*)Real_GetRawInputData) {
                    replacement = (void*)Hook_GetRawInputData;
                }

                if (replacement) {
                    DWORD oldProt = 0;
                    if (VirtualProtect(&iatThunk->u1.Function, sizeof(void*), PAGE_EXECUTE_READWRITE, &oldProt)) {
                        iatThunk->u1.Function = (ULONG_PTR)replacement;
                        VirtualProtect(&iatThunk->u1.Function, sizeof(void*), oldProt, &oldProt);
                    }
                }
            }
        }
    } __except (EXCEPTION_EXECUTE_HANDLER) {
        // Ignore unloaded or packed modules safely
    }
}

static void PatchAllModulesIAT() {
    DWORD pid = GetCurrentProcessId();
    HANDLE snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid);
    if (snap == INVALID_HANDLE_VALUE) {
        PatchModuleIAT(GetModuleHandleW(NULL));
        return;
    }
    HMODULE selfMod = NULL;
    GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        (LPCWSTR)&PatchAllModulesIAT,
        &selfMod
    );

    MODULEENTRY32W me;
    me.dwSize = sizeof(me);
    if (Module32FirstW(snap, &me)) {
        do {
            if (!ShouldSkipModule(me.hModule, selfMod)) {
                PatchModuleIAT(me.hModule);
            }
        } while (Module32NextW(snap, &me));
    }
    CloseHandle(snap);
}

// ───────────────────────────── window watcher ─────────────────────────────

struct BestWindowSearch {
    HWND bestHwnd;
    LONGLONG bestArea;
};

static BOOL CALLBACK FindGameWindowProc(HWND hwnd, LPARAM lParam) {
    DWORD pid = 0;
    GetWindowThreadProcessId(hwnd, &pid);
    if (pid != GetCurrentProcessId()) return TRUE;
    if (!IsWindowVisible(hwnd)) return TRUE;
    LONG exStyle = GetWindowLongW(hwnd, GWL_EXSTYLE);
    if (exStyle & WS_EX_TOOLWINDOW) return TRUE;
    if (GetWindowTextLengthW(hwnd) <= 0) return TRUE;

    RECT cr = { 0, 0, 0, 0 };
    GetClientRect(hwnd, &cr);
    LONGLONG area = (LONGLONG)(cr.right - cr.left) * (LONGLONG)(cr.bottom - cr.top);

    BestWindowSearch* search = (BestWindowSearch*)lParam;
    if (!search->bestHwnd || area > search->bestArea) {
        search->bestHwnd = hwnd;
        search->bestArea = area;
    }
    return TRUE;
}

static void AttachToGameWindow(HWND newHwnd) {
    if (!newHwnd || !IsWindow(newHwnd)) return;

    HWND prevHwnd = g_gameHwnd;
    WNDPROC prevOrig = g_origWndProc;
    BOOL prevUnicode = g_isUnicode;
    if (prevHwnd && prevHwnd != newHwnd && IsWindow(prevHwnd) && prevOrig) {
        if (prevUnicode) {
            SetWindowLongPtrW(prevHwnd, GWLP_WNDPROC, (LONG_PTR)prevOrig);
        } else {
            SetWindowLongPtrA(prevHwnd, GWLP_WNDPROC, (LONG_PTR)prevOrig);
        }
    }

    BOOL unicode = IsWindowUnicode(newHwnd);
    WNDPROC curProc = unicode
        ? (WNDPROC)GetWindowLongPtrW(newHwnd, GWLP_WNDPROC)
        : (WNDPROC)GetWindowLongPtrA(newHwnd, GWLP_WNDPROC);

    // Store g_isUnicode & g_origWndProc BEFORE installing SubclassWndProc to avoid any NULL race
    g_isUnicode = unicode;
    g_gameHwnd = newHwnd;
    if (curProc && curProc != SubclassWndProc) {
        g_origWndProc = curProc;
        WNDPROC actualPrev = unicode
            ? (WNDPROC)SetWindowLongPtrW(newHwnd, GWLP_WNDPROC, (LONG_PTR)SubclassWndProc)
            : (WNDPROC)SetWindowLongPtrA(newHwnd, GWLP_WNDPROC, (LONG_PTR)SubclassWndProc);
        if (actualPrev && actualPrev != SubclassWndProc) {
            g_origWndProc = actualPrev;
        }
    }

    PatchAllModulesIAT();
    TryHookDirectInput8();

    if (IsEnabled()) {
        if (unicode) {
            PostMessageW(newHwnd, WM_ACTIVATEAPP, TRUE, 0);
            PostMessageW(newHwnd, WM_ACTIVATE, WA_ACTIVE, 0);
            PostMessageW(newHwnd, WM_SETFOCUS, 0, 0);
        } else {
            PostMessageA(newHwnd, WM_ACTIVATEAPP, TRUE, 0);
            PostMessageA(newHwnd, WM_ACTIVATE, WA_ACTIVE, 0);
            PostMessageA(newHwnd, WM_SETFOCUS, 0, 0);
        }
    }
}

static DWORD WINAPI InitBgInputThread(LPVOID lpParam) {
    g_ctrlMsg = RegisterWindowMessageW(L"KIROKU_BGINPUT_CTRL");
    PatchAllModulesIAT();
    TryHookDirectInput8();

    for (;;) {
        // Lazily hook DirectInput8 if the game loaded dinput8.dll dynamically after injection
        if (InterlockedCompareExchange(&g_diHooked, 0, 0) == 0) {
            TryHookDirectInput8();
        }

        BestWindowSearch search = { NULL, -1 };
        EnumWindows(FindGameWindowProc, (LPARAM)&search);

        HWND cur = g_gameHwnd;
        BOOL currentDead = (!cur || !IsWindow(cur) || !IsWindowVisible(cur));
        if (search.bestHwnd) {
            if (currentDead) {
                AttachToGameWindow(search.bestHwnd);
            } else if (search.bestHwnd != cur) {
                RECT curRect = { 0, 0, 0, 0 };
                GetClientRect(cur, &curRect);
                LONGLONG curArea = (LONGLONG)(curRect.right - curRect.left) * (LONGLONG)(curRect.bottom - curRect.top);
                if (search.bestArea > curArea) {
                    AttachToGameWindow(search.bestHwnd);
                }
            }
        } else if (currentDead) {
            g_gameHwnd = NULL;
            g_origWndProc = NULL;
        }

        Sleep(g_gameHwnd ? 500 : 200);
    }
    return 0;
}

BOOL APIENTRY DllMain(HMODULE hModule, DWORD ul_reason_for_call, LPVOID lpReserved) {
    if (ul_reason_for_call == DLL_PROCESS_ATTACH) {
        DisableThreadLibraryCalls(hModule);
        HANDLE hThread = CreateThread(NULL, 0, InitBgInputThread, NULL, 0, NULL);
        if (hThread) CloseHandle(hThread);
    }
    return TRUE;
}
