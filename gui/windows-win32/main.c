/*
 * Scriptosyne Windows Graphical Utility (Native Win32 API)
 *
 * Compact, Keka-inspired native frontend using only existing Windows system
 * libraries (user32, gdi32, comctl32, shell32, comdlg32). Zero .NET, Qt, GTK,
 * or Electron dependencies. Communicates with `scs.exe gui-engine` over stdio
 * pipes using protocol v1.0.
 *
 * Build (MSVC):
 *   cl /O2 /W3 gui\windows-win32\main.c user32.lib gdi32.lib comctl32.lib shell32.lib comdlg32.lib /Fe:Scriptosyne.exe
 * Build (MinGW-w64):
 *   x86_64-w64-mingw32-gcc -O2 -Os -s -mwindows gui/windows-win32/main.c -lcomctl32 -lshell32 -lcomdlg32 -lgdi32 -o Scriptosyne.exe
 */

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <commctrl.h>
#include <commdlg.h>
#include <shellapi.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define IDC_CHK_AUTO    101
#define IDC_EDIT_DEST   102
#define IDC_PROGRESS    103
#define IDC_BTN_INIT    201
#define IDC_BTN_OPEN    202
#define IDC_BTN_COMMIT  203
#define IDC_BTN_VERIFY  204
#define IDC_BTN_RECOVER 205
#define IDC_BTN_EJECT   206
#define IDC_BTN_BROWSE  207

static HWND g_hwnd = NULL;
static HWND g_lbl_title, g_lbl_sub, g_chk_auto, g_edit_dest, g_lbl_stats, g_lbl_status, g_prog;
static HWND g_btn_commit, g_btn_eject;
static char g_workspace[MAX_PATH] = {0};
static char g_disc_name[128] = "No Disc Initialized";
static char g_disc_id[64] = "-";
static int g_pending_count = 0;
static int g_recording = 0;

static void json_escape(const char *src, char *dst, size_t cap) {
    size_t j = 0;
    if (j + 1 < cap) dst[j++] = '"';
    for (; *src && j + 3 < cap; src++) {
        if (*src == '"' || *src == '\\') { dst[j++] = '\\'; dst[j++] = *src; }
        else if (*src == '\n') { dst[j++] = '\\'; dst[j++] = 'n'; }
        else dst[j++] = *src;
    }
    if (j + 1 < cap) dst[j++] = '"';
    dst[j] = '\0';
}

static int json_get_str(const char *json, const char *key, char *out, size_t cap) {
    char pat[128];
    snprintf(pat, sizeof(pat), "\"%s\":\"", key);
    const char *p = strstr(json, pat);
    if (!p) return 0;
    p += strlen(pat);
    size_t i = 0;
    while (*p && *p != '"' && i + 1 < cap) {
        if (*p == '\\' && p[1]) p++;
        out[i++] = *p++;
    }
    out[i] = '\0';
    return 1;
}

static long long json_get_int(const char *json, const char *key, long long def) {
    char pat[128];
    snprintf(pat, sizeof(pat), "\"%s\":", key);
    const char *p = strstr(json, pat);
    if (!p) return def;
    p += strlen(pat);
    return _strtoi64(p, NULL, 10);
}

static int json_is_ok(const char *json) {
    return strstr(json, "\"ok\":true") != NULL;
}

static void fmt_bytes(long long b, char *out, size_t cap) {
    if (b < 0) b = 0;
    double d = (double)b;
    if (d >= 1073741824.0) snprintf(out, cap, "%.2f GiB", d / 1073741824.0);
    else if (d >= 1048576.0) snprintf(out, cap, "%.2f MiB", d / 1048576.0);
    else if (d >= 1024.0) snprintf(out, cap, "%.2f KiB", d / 1024.0);
    else snprintf(out, cap, "%lld B", b);
}

static int engine_call(const char *cmd, const char *params_json, char *resp_out, size_t resp_cap) {
    resp_out[0] = '\0';
    SECURITY_ATTRIBUTES sa = { sizeof(SECURITY_ATTRIBUTES), NULL, TRUE };
    HANDLE in_rd = NULL, in_wr = NULL, out_rd = NULL, out_wr = NULL;
    if (!CreatePipe(&in_rd, &in_wr, &sa, 0) || !CreatePipe(&out_rd, &out_wr, &sa, 0)) return 0;
    SetHandleInformation(in_wr, HANDLE_FLAG_INHERIT, 0);
    SetHandleInformation(out_rd, HANDLE_FLAG_INHERIT, 0);

    STARTUPINFOA si;
    PROCESS_INFORMATION pi;
    ZeroMemory(&si, sizeof(si));
    ZeroMemory(&pi, sizeof(pi));
    si.cb = sizeof(si);
    si.dwFlags = STARTF_USESTDHANDLES;
    si.hStdInput = in_rd;
    si.hStdOutput = out_wr;
    si.hStdError = out_wr;

    char cmdline[1024];
    snprintf(cmdline, sizeof(cmdline), "scs.exe --workspace \"%s\" gui-engine", g_workspace);
    BOOL ok = CreateProcessA(NULL, cmdline, NULL, NULL, TRUE, CREATE_NO_WINDOW, NULL, NULL, &si, &pi);
    CloseHandle(in_rd);
    CloseHandle(out_wr);
    if (!ok) {
        CloseHandle(in_wr);
        CloseHandle(out_rd);
        snprintf(resp_out, resp_cap, "{\"ok\":false,\"error\":{\"message\":\"Cannot launch scs.exe\"}}");
        return 0;
    }

    char req[8192];
    snprintf(req, sizeof(req),
             "{\"id\":1,\"protocol\":\"1.0\",\"cmd\":\"%s\",\"params\":%s}\n"
             "{\"id\":0,\"protocol\":\"1.0\",\"cmd\":\"shutdown\"}\n",
             cmd, params_json ? params_json : "{}");
    DWORD written = 0;
    WriteFile(in_wr, req, (DWORD)strlen(req), &written, NULL);
    CloseHandle(in_wr);

    char buf[16384];
    size_t total = 0;
    DWORD rd = 0;
    while (total + 1 < sizeof(buf) && ReadFile(out_rd, buf + total, (DWORD)(sizeof(buf) - 1 - total), &rd, NULL) && rd > 0) {
        total += rd;
    }
    buf[total] = '\0';
    CloseHandle(out_rd);
    WaitForSingleObject(pi.hProcess, 10000);
    CloseHandle(pi.hProcess);
    CloseHandle(pi.hThread);

    // Extract response line for id=1
    char *line = strtok(buf, "\r\n");
    while (line) {
        if (strstr(line, "\"type\":\"response\"") && strstr(line, "\"id\":1")) {
            snprintf(resp_out, resp_cap, "%s", line);
            return 1;
        }
        line = strtok(NULL, "\r\n");
    }
    return 0;
}

static void refresh_ui(void) {
    char st[8192], cap[8192];
    if (engine_call("status", "{}", st, sizeof(st)) && json_is_ok(st)) {
        json_get_str(st, "volume_label", g_disc_name, sizeof(g_disc_name));
        json_get_str(st, "disc_id", g_disc_id, sizeof(g_disc_id));
        long long gen = json_get_int(st, "generation", 0);
        g_pending_count = (int)json_get_int(st, "pending_total", 0);
        char sub[160];
        snprintf(sub, sizeof(sub), "8 cm 1.46 GB DVD-RW  |  Gen %lld", gen);
        SetWindowTextA(g_lbl_title, g_disc_name);
        SetWindowTextA(g_lbl_sub, sub);
    } else {
        SetWindowTextA(g_lbl_title, "No Disc Initialized");
        SetWindowTextA(g_lbl_sub, "8 cm 1.46 GB DVD-RW  |  Click Initialize Disc");
        g_pending_count = 0;
    }

    if (engine_call("capacity", "{}", cap, sizeof(cap)) && json_is_ok(cap)) {
        int has_p = strstr(cap, "\"has_pending_changes\":true") != NULL;
        long long logical = json_get_int(cap, has_p ? "merged_logical_bytes" : "logical_bytes", 0);
        long long comp = json_get_int(cap, has_p ? "estimated_commit_archive_bytes" : "actual_compressed_archive_bytes", 0);
        long long rem = json_get_int(cap, has_p ? "estimated_remaining_physical_bytes" : "remaining_physical_bytes", 0);
        long long dedup = json_get_int(cap, has_p ? "estimated_dedup_saved_bytes" : "dedup_saved_bytes", 0);
        long long jxl = json_get_int(cap, has_p ? "estimated_jxl_saved_bytes" : "jxl_saved_bytes", 0);

        char s_log[32], s_cmp[32], s_rem[32], s_sav[32], text[512];
        fmt_bytes(logical, s_log, sizeof(s_log));
        fmt_bytes(comp, s_cmp, sizeof(s_cmp));
        fmt_bytes(rem, s_rem, sizeof(s_rem));
        fmt_bytes(dedup + jxl, s_sav, sizeof(s_sav));
        snprintf(text, sizeof(text),
                 "Logical size: %s   |   Compressed: %s\r\n"
                 "Remaining: %s   |   Savings: %s\r\n"
                 "Pending uncommitted changes: %d staged",
                 s_log, s_cmp, s_rem, s_sav, g_pending_count);
        SetWindowTextA(g_lbl_stats, text);
    }
    EnableWindow(g_btn_commit, g_pending_count > 0 && !g_recording);
}

static void draw_symbol(HDC hdc, int ox, int oy, int w, int h) {
    HPEN thin = CreatePen(PS_SOLID, 2, RGB(128, 128, 128));
    HPEN thick = CreatePen(PS_SOLID, 4, RGB(128, 128, 128));
    HBRUSH hollow = (HBRUSH)GetStockObject(HOLLOW_BRUSH);
    HGDIOBJ old_pen = SelectObject(hdc, thin);
    HGDIOBJ old_br = SelectObject(hdc, hollow);

    // Outer optical disc & center hub
    Ellipse(hdc, ox + (w * 7) / 100, oy + (h * 7) / 100, ox + (w * 93) / 100, oy + (h * 93) / 100);
    Ellipse(hdc, ox + (w * 41) / 100, oy + (h * 41) / 100, ox + (w * 59) / 100, oy + (h * 59) / 100);

    // Stylized S curve
    SelectObject(hdc, thick);
    POINT upper[4] = {
        { ox + (w * 66) / 100, oy + (h * 20) / 100 },
        { ox + (w * 29) / 100, oy + (h * 20) / 100 },
        { ox + (w * 29) / 100, oy + (h * 44) / 100 },
        { ox + (w * 43) / 100, oy + (h * 47) / 100 }
    };
    POINT lower[4] = {
        { ox + (w * 57) / 100, oy + (h * 53) / 100 },
        { ox + (w * 71) / 100, oy + (h * 56) / 100 },
        { ox + (w * 71) / 100, oy + (h * 80) / 100 },
        { ox + (w * 34) / 100, oy + (h * 80) / 100 }
    };
    PolyBezier(hdc, upper, 4);
    PolyBezier(hdc, lower, 4);

    // Optical glints
    SelectObject(hdc, thin);
    MoveToEx(hdc, ox + (w * 76) / 100, oy + (h * 25) / 100, NULL);
    LineTo(hdc, ox + (w * 84) / 100, oy + (h * 33) / 100);
    MoveToEx(hdc, ox + (w * 16) / 100, oy + (h * 67) / 100, NULL);
    LineTo(hdc, ox + (w * 24) / 100, oy + (h * 75) / 100);

    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_br);
    DeleteObject(thin);
    DeleteObject(thick);
}

static void import_single_path(const char *path) {
    char esc_path[1024], esc_dest[512], dest[256] = {0}, params[2048], resp[4096];
    json_escape(path, esc_path, sizeof(esc_path));
    int auto_org = (SendMessageA(g_chk_auto, BM_GETCHECK, 0, 0) == BST_CHECKED);
    GetWindowTextA(g_edit_dest, dest, sizeof(dest));

    if (auto_org) {
        snprintf(params, sizeof(params), "{\"paths\":[%s],\"mode\":\"auto\"}", esc_path);
    } else if (dest[0] != '\0') {
        json_escape(dest, esc_dest, sizeof(esc_dest));
        snprintf(params, sizeof(params), "{\"paths\":[%s],\"mode\":\"manual\",\"dest_folder\":%s}", esc_path, esc_dest);
    } else {
        snprintf(params, sizeof(params), "{\"paths\":[%s],\"mode\":\"preserve\"}", esc_path);
    }

    SendMessageA(g_prog, PBM_SETPOS, 40, 0);
    engine_call("import", params, resp, sizeof(resp));
    SendMessageA(g_prog, PBM_SETPOS, 100, 0);
    SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Staged files in persistent overlay" : "Import failed");
    refresh_ui();
}

static LRESULT CALLBACK WndProc(HWND hwnd, UINT msg, WPARAM wp, LPARAM lp) {
    switch (msg) {
        case WM_PAINT: {
            PAINTSTRUCT ps;
            HDC hdc = BeginPaint(hwnd, &ps);
            draw_symbol(hdc, 14, 12, 56, 42);
            EndPaint(hwnd, &ps);
            return 0;
        }
        case WM_DROPFILES: {
            HDROP hdrop = (HDROP)wp;
            UINT count = DragQueryFileA(hdrop, 0xFFFFFFFF, NULL, 0);
            for (UINT i = 0; i < count; i++) {
                char fpath[MAX_PATH];
                if (DragQueryFileA(hdrop, i, fpath, sizeof(fpath)) > 0) {
                    size_t len = strlen(fpath);
                    if (count == 1 && len > 4 && _stricmp(fpath + len - 4, ".scs") == 0) {
                        char esc[1024], params[1200], resp[2048];
                        json_escape(fpath, esc, sizeof(esc));
                        snprintf(params, sizeof(params), "{\"archive_path\":%s}", esc);
                        engine_call("attach", params, resp, sizeof(resp));
                        SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Attached .scs archive" : "Attach failed");
                        refresh_ui();
                    } else {
                        import_single_path(fpath);
                    }
                }
            }
            DragFinish(hdrop);
            return 0;
        }
        case WM_COMMAND: {
            char resp[4096];
            switch (LOWORD(wp)) {
                case IDC_BTN_INIT:
                    engine_call("init", "{\"label\":\"Scriptosyne_8cm\",\"media\":\"dvd-rw-8cm\"}", resp, sizeof(resp));
                    SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Initialized 8 cm DVD-RW volume" : "Init failed (already initialized?)");
                    refresh_ui();
                    break;
                case IDC_BTN_BROWSE: {
                    char fname[MAX_PATH] = {0};
                    OPENFILENAMEA ofn;
                    ZeroMemory(&ofn, sizeof(ofn));
                    ofn.lStructSize = sizeof(ofn);
                    ofn.hwndOwner = hwnd;
                    ofn.lpstrFile = fname;
                    ofn.nMaxFile = sizeof(fname);
                    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;
                    if (GetOpenFileNameA(&ofn)) import_single_path(fname);
                    break;
                }
                case IDC_BTN_OPEN:
                    ShellExecuteA(hwnd, "open", g_workspace, NULL, NULL, SW_SHOWNORMAL);
                    SetWindowTextA(g_lbl_status, "Opened workspace in Explorer (mount via WinFsp when installed)");
                    break;
                case IDC_BTN_COMMIT: {
                    char msgbox[512];
                    snprintf(msgbox, sizeof(msgbox),
                             "Confirm optical disc recording?\n\nDisc: %s (%s)\nPending staged changes: %d\n\n"
                             "A verified local recovery image will be preserved before rewriting media.",
                             g_disc_name, g_disc_id, g_pending_count);
                    if (MessageBoxA(hwnd, msgbox, "Confirm Recording", MB_YESNO | MB_ICONWARNING) == IDYES) {
                        g_recording = 1;
                        EnableWindow(g_btn_eject, FALSE);
                        SendMessageA(g_prog, PBM_SETPOS, 50, 0);
                        engine_call("commit", "{\"confirm_record\":true,\"mode\":\"auto\",\"backend\":\"sim\",\"device\":\"scriptosyne-win.img\"}", resp, sizeof(resp));
                        g_recording = 0;
                        EnableWindow(g_btn_eject, TRUE);
                        SendMessageA(g_prog, PBM_SETPOS, 100, 0);
                        SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Recorded and verified bit-perfect" : "Commit failed");
                        refresh_ui();
                    }
                    break;
                }
                case IDC_BTN_VERIFY:
                    SendMessageA(g_prog, PBM_SETPOS, 40, 0);
                    engine_call("verify", "{}", resp, sizeof(resp));
                    SendMessageA(g_prog, PBM_SETPOS, 100, 0);
                    SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Integrity verification passed" : "Verification failed");
                    break;
                case IDC_BTN_RECOVER:
                    engine_call("recover", "{}", resp, sizeof(resp));
                    SetWindowTextA(g_lbl_status, "Recovery check completed");
                    refresh_ui();
                    break;
                case IDC_BTN_EJECT:
                    if (g_recording) break;
                    if (g_pending_count > 0) {
                        if (MessageBoxA(hwnd, "Uncommitted staged changes exist. Eject anyway?", "Uncommitted Changes", MB_YESNO | MB_ICONWARNING) != IDYES) break;
                    }
                    engine_call("eject", "{\"force\":true}", resp, sizeof(resp));
                    SetWindowTextA(g_lbl_status, json_is_ok(resp) ? "Disc ejected safely" : "Eject failed");
                    break;
            }
            return 0;
        }
        case WM_DESTROY:
            PostQuitMessage(0);
            return 0;
    }
    return DefWindowProcA(hwnd, msg, wp, lp);
}

int WINAPI WinMain(HINSTANCE hInst, HINSTANCE hPrev, LPSTR lpCmdLine, int nCmdShow) {
    (void)hPrev;
    InitCommonControls();

    const char *appdata = getenv("LOCALAPPDATA");
    snprintf(g_workspace, sizeof(g_workspace), "%s\\Scriptosyne\\volumes\\default", appdata ? appdata : ".");

    WNDCLASSA wc;
    ZeroMemory(&wc, sizeof(wc));
    wc.lpfnWndProc = WndProc;
    wc.hInstance = hInst;
    wc.hCursor = LoadCursor(NULL, IDC_ARROW);
    wc.hbrBackground = (HBRUSH)(COLOR_WINDOW + 1);
    wc.lpszClassName = "ScriptosyneWin32";
    RegisterClassA(&wc);

    g_hwnd = CreateWindowExA(
        WS_EX_ACCEPTFILES, "ScriptosyneWin32", "Scriptosyne",
        WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX,
        CW_USEDEFAULT, CW_USEDEFAULT, 446, 470, NULL, NULL, hInst, NULL);

    g_lbl_title = CreateWindowA("STATIC", "Scriptosyne", WS_VISIBLE | WS_CHILD, 80, 14, 340, 20, g_hwnd, NULL, hInst, NULL);
    g_lbl_sub = CreateWindowA("STATIC", "8 cm 1.46 GB DVD-RW", WS_VISIBLE | WS_CHILD, 80, 34, 340, 18, g_hwnd, NULL, hInst, NULL);

    CreateWindowA("BUTTON", "Drop files, folders, or .scs archives here (or click to browse)",
                  WS_VISIBLE | WS_CHILD | BS_PUSHBUTTON, 14, 66, 404, 70, g_hwnd, (HMENU)IDC_BTN_BROWSE, hInst, NULL);

    g_chk_auto = CreateWindowA("BUTTON", "Automatic file organization (Photographs, Documents, Software...)",
                               WS_VISIBLE | WS_CHILD | BS_AUTOCHECKBOX, 14, 144, 404, 22, g_hwnd, (HMENU)IDC_CHK_AUTO, hInst, NULL);
    SendMessageA(g_chk_auto, BM_SETCHECK, BST_CHECKED, 0);

    CreateWindowA("STATIC", "Manual folder:", WS_VISIBLE | WS_CHILD, 14, 174, 96, 20, g_hwnd, NULL, hInst, NULL);
    g_edit_dest = CreateWindowExA(WS_EX_CLIENTEDGE, "EDIT", "", WS_VISIBLE | WS_CHILD | ES_AUTOHSCROLL, 114, 170, 304, 24, g_hwnd, (HMENU)IDC_EDIT_DEST, hInst, NULL);

    g_lbl_stats = CreateWindowExA(WS_EX_STATICEDGE, "STATIC", "", WS_VISIBLE | WS_CHILD, 14, 204, 404, 64, g_hwnd, NULL, hInst, NULL);
    g_lbl_status = CreateWindowA("STATIC", "Drop files or folders to stage onto disc", WS_VISIBLE | WS_CHILD, 14, 276, 404, 20, g_hwnd, NULL, hInst, NULL);
    g_prog = CreateWindowExA(0, PROGRESS_CLASSA, NULL, WS_VISIBLE | WS_CHILD, 14, 298, 404, 18, g_hwnd, (HMENU)IDC_PROGRESS, hInst, NULL);

    CreateWindowA("BUTTON", "Initialize Disc", WS_VISIBLE | WS_CHILD, 14, 330, 128, 34, g_hwnd, (HMENU)IDC_BTN_INIT, hInst, NULL);
    CreateWindowA("BUTTON", "Open in Explorer", WS_VISIBLE | WS_CHILD, 152, 330, 128, 34, g_hwnd, (HMENU)IDC_BTN_OPEN, hInst, NULL);
    g_btn_commit = CreateWindowA("BUTTON", "Commit Changes", WS_VISIBLE | WS_CHILD, 290, 330, 128, 34, g_hwnd, (HMENU)IDC_BTN_COMMIT, hInst, NULL);
    CreateWindowA("BUTTON", "Verify Integrity", WS_VISIBLE | WS_CHILD, 14, 374, 128, 34, g_hwnd, (HMENU)IDC_BTN_VERIFY, hInst, NULL);
    CreateWindowA("BUTTON", "Recover", WS_VISIBLE | WS_CHILD, 152, 374, 128, 34, g_hwnd, (HMENU)IDC_BTN_RECOVER, hInst, NULL);
    g_btn_eject = CreateWindowA("BUTTON", "Eject", WS_VISIBLE | WS_CHILD, 290, 374, 128, 34, g_hwnd, (HMENU)IDC_BTN_EJECT, hInst, NULL);

    ShowWindow(g_hwnd, nCmdShow);
    UpdateWindow(g_hwnd);

    // Handle double-clicked .scs archive passed on command line
    if (lpCmdLine && lpCmdLine[0] != '\0') {
        char cleaned[MAX_PATH];
        const char *p = lpCmdLine;
        if (*p == '"') p++;
        strncpy(cleaned, p, sizeof(cleaned) - 1);
        cleaned[sizeof(cleaned) - 1] = '\0';
        size_t n = strlen(cleaned);
        if (n > 0 && cleaned[n - 1] == '"') cleaned[n - 1] = '\0';
        if (n > 4 && _stricmp(cleaned + strlen(cleaned) - 4, ".scs") == 0) {
            char esc[1024], params[1200], resp[2048];
            json_escape(cleaned, esc, sizeof(esc));
            snprintf(params, sizeof(params), "{\"archive_path\":%s}", esc);
            engine_call("attach", params, resp, sizeof(resp));
        }
    }

    refresh_ui();

    MSG msg;
    while (GetMessageA(&msg, NULL, 0, 0) > 0) {
        TranslateMessage(&msg);
        DispatchMessageA(&msg);
    }
    return 0;
}
