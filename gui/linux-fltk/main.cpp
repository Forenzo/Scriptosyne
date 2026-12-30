/*
 * Scriptosyne Linux Graphical Utility (FLTK — X11 / Wayland compatible)
 *
 * Compact, Keka-inspired native frontend communicating exclusively with the
 * shared Rust engine (`scs gui-engine`) via newline-delimited JSON over stdio.
 * Zero GTK, Qt, Electron, or background daemon dependencies.
 */

#include <FL/Fl.H>
#include <FL/Fl_Box.H>
#include <FL/Fl_Button.H>
#include <FL/Fl_Check_Button.H>
#include <FL/Fl_Input.H>
#include <FL/Fl_Native_File_Chooser.H>
#include <FL/Fl_Progress.H>
#include <FL/Fl_Window.H>
#include <FL/fl_ask.H>
#include <FL/fl_draw.H>

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sstream>
#include <string>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>
#include <vector>

static std::string g_workspace;
static std::string g_scs_bin = "scs";
static bool g_recording = false;
static int g_pending_count = 0;
static std::string g_disc_id = "—";
static std::string g_disc_name = "No Disc Initialized";

// Minimal JSON string escaper & field extractors (zero external JSON libraries)
static std::string json_escape(const std::string &s) {
    std::string out = "\"";
    for (unsigned char c : s) {
        if (c == '"' || c == '\\') { out.push_back('\\'); out.push_back(c); }
        else if (c == '\n') out += "\\n";
        else if (c == '\r') out += "\\r";
        else if (c == '\t') out += "\\t";
        else out.push_back((char)c);
    }
    out.push_back('"');
    return out;
}

static std::string json_get_str(const std::string &json, const std::string &key, const std::string &def = "") {
    std::string pat = "\"" + key + "\":\"";
    size_t p = json.find(pat);
    if (p == std::string::npos) return def;
    p += pat.size();
    std::string out;
    while (p < json.size() && json[p] != '"') {
        if (json[p] == '\\' && p + 1 < json.size()) p++;
        out.push_back(json[p++]);
    }
    return out;
}

static long long json_get_int(const std::string &json, const std::string &key, long long def = 0) {
    std::string pat = "\"" + key + "\":";
    size_t p = json.find(pat);
    if (p == std::string::npos) return def;
    p += pat.size();
    return std::strtoll(json.c_str() + p, nullptr, 10);
}

static bool json_get_bool(const std::string &json, const std::string &key, bool def = false) {
    std::string pat = "\"" + key + "\":";
    size_t p = json.find(pat);
    if (p == std::string::npos) return def;
    p += pat.size();
    if (json.compare(p, 4, "true") == 0) return true;
    if (json.compare(p, 5, "false") == 0) return false;
    return def;
}

static std::string fmt_bytes(long long b) {
    if (b < 0) b = 0;
    char buf[64];
    double d = (double)b;
    if (d >= 1024.0 * 1024.0 * 1024.0) std::snprintf(buf, sizeof(buf), "%.2f GiB", d / (1024.0 * 1024.0 * 1024.0));
    else if (d >= 1024.0 * 1024.0) std::snprintf(buf, sizeof(buf), "%.2f MiB", d / (1024.0 * 1024.0));
    else if (d >= 1024.0) std::snprintf(buf, sizeof(buf), "%.2f KiB", d / 1024.0);
    else std::snprintf(buf, sizeof(buf), "%lld B", b);
    return buf;
}

// Run a single JSON-RPC v1.0 command against `scs --workspace <DIR> gui-engine`
static std::string engine_call(const std::string &cmd, const std::string &params_json = "{}") {
    int in_pipe[2], out_pipe[2];
    if (pipe(in_pipe) != 0 || pipe(out_pipe) != 0) return "{\"ok\":false}";
    pid_t pid = fork();
    if (pid == 0) {
        dup2(in_pipe[0], STDIN_FILENO);
        dup2(out_pipe[1], STDOUT_FILENO);
        close(in_pipe[0]); close(in_pipe[1]);
        close(out_pipe[0]); close(out_pipe[1]);
        execlp(g_scs_bin.c_str(), g_scs_bin.c_str(),
               "--workspace", g_workspace.c_str(), "gui-engine", (char *)nullptr);
        _exit(127);
    }
    close(in_pipe[0]);
    close(out_pipe[1]);

    std::string req = "{\"id\":1,\"protocol\":\"1.0\",\"cmd\":" + json_escape(cmd) +
                      ",\"params\":" + params_json + "}\n"
                      "{\"id\":0,\"protocol\":\"1.0\",\"cmd\":\"shutdown\"}\n";
    ssize_t unused = write(in_pipe[1], req.data(), req.size());
    (void)unused;
    close(in_pipe[1]);

    std::string all;
    char buf[4096];
    ssize_t n;
    while ((n = read(out_pipe[0], buf, sizeof(buf))) > 0) {
        all.append(buf, (size_t)n);
    }
    close(out_pipe[0]);
    waitpid(pid, nullptr, 0);

    std::istringstream iss(all);
    std::string line, last_resp;
    while (std::getline(iss, line)) {
        if (line.find("\"type\":\"response\"") != std::string::npos &&
            line.find("\"id\":1") != std::string::npos) {
            last_resp = line;
        }
    }
    return last_resp.empty() ? "{\"ok\":false}" : last_resp;
}

// Official Scriptosyne vector symbol widget (mirrors assets/logo.svg)
class SymbolWidget : public Fl_Widget {
public:
    SymbolWidget(int X, int Y, int W, int H) : Fl_Widget(X, Y, W, H) {}
    void draw() override {
        fl_push_clip(x(), y(), w(), h());
        fl_color(FL_DARK3);
        fl_line_style(FL_SOLID | FL_CAP_ROUND, 2);
        double sx = (double)w() / 100.0;
        double sy = (double)h() / 100.0;
        auto px = [&](double v) { return x() + (int)(v * sx); };
        auto py = [&](double v) { return y() + (int)(v * sy); };
        // Outer optical disc & inner hub
        fl_arc(px(7), py(7), (int)(86 * sx), (int)(86 * sy), 0, 360);
        fl_arc(px(41), py(41), (int)(18 * sx), (int)(18 * sy), 0, 360);
        // Stylized S curve
        fl_line_style(FL_SOLID | FL_CAP_ROUND, 3);
        fl_begin_line();
        fl_vertex(px(66), py(20));
        fl_vertex(px(45), py(20));
        fl_curve(px(45), py(20), px(29), py(20), px(29), py(34), px(43), py(47));
        fl_end_line();
        fl_begin_line();
        fl_curve(px(57), py(53), px(71), py(56), px(71), py(80), px(55), py(80));
        fl_vertex(px(34), py(80));
        fl_end_line();
        // Optical glints
        fl_line_style(FL_SOLID | FL_CAP_ROUND, 2);
        fl_line(px(76), py(25), px(84), py(33));
        fl_line(px(16), py(67), px(24), py(75));
        fl_line_style(0);
        fl_pop_clip();
    }
};

struct AppUI {
    Fl_Window *win;
    Fl_Box *lbl_title;
    Fl_Box *lbl_sub;
    Fl_Check_Button *chk_auto;
    Fl_Input *inp_dest;
    Fl_Box *lbl_stats;
    Fl_Box *lbl_status;
    Fl_Progress *prog;
    Fl_Button *btn_commit;
    Fl_Button *btn_eject;
};

static AppUI g_ui;

static void refresh_ui() {
    std::string st = engine_call("status");
    std::string cap = engine_call("capacity");

    if (json_get_bool(st, "ok")) {
        g_disc_name = json_get_str(st, "volume_label", "Scriptosyne");
        g_disc_id = json_get_str(st, "disc_id", "—");
        std::string media = json_get_str(st, "media", "dvd-rw-8cm");
        long long gen = json_get_int(st, "generation", 0);
        g_pending_count = (int)json_get_int(st, "pending_total", 0);
        std::string sub = (media == "dvd-rw-8cm" ? "8 cm 1.46 GB DVD-RW" : "12 cm 4.7 GB DVD-RW")
                          + std::string("  |  Gen ") + std::to_string(gen);
        g_ui.lbl_title->copy_label(g_disc_name.c_str());
        g_ui.lbl_sub->copy_label(sub.c_str());
    } else {
        g_disc_name = "No Disc Initialized";
        g_disc_id = "—";
        g_pending_count = 0;
        g_ui.lbl_title->copy_label("No Disc Initialized");
        g_ui.lbl_sub->copy_label("8 cm 1.46 GB DVD-RW  |  Click Initialize Disc");
    }

    if (json_get_bool(cap, "ok")) {
        bool has_p = json_get_bool(cap, "has_pending_changes");
        long long logical = json_get_int(cap, has_p ? "merged_logical_bytes" : "logical_bytes");
        long long comp = json_get_int(cap, has_p ? "estimated_commit_archive_bytes" : "actual_compressed_archive_bytes");
        long long rem = json_get_int(cap, has_p ? "estimated_remaining_physical_bytes" : "remaining_physical_bytes");
        long long dedup = json_get_int(cap, has_p ? "estimated_dedup_saved_bytes" : "dedup_saved_bytes");
        long long jxl = json_get_int(cap, has_p ? "estimated_jxl_saved_bytes" : "jxl_saved_bytes");

        std::ostringstream oss;
        oss << "Logical size: " << fmt_bytes(logical) << "   |   Compressed: " << fmt_bytes(comp) << "\n"
            << "Remaining: " << fmt_bytes(rem) << "   |   Savings: " << fmt_bytes(dedup + jxl) << "\n"
            << "Pending uncommitted changes: " << g_pending_count << " staged";
        g_ui.lbl_stats->copy_label(oss.str().c_str());
    }
    if (g_pending_count > 0) g_ui.btn_commit->activate();
    else g_ui.btn_commit->deactivate();
    g_ui.win->redraw();
}

static void import_paths(const std::vector<std::string> &paths) {
    if (paths.empty()) return;
    bool auto_org = g_ui.chk_auto->value() != 0;
    std::string dest = g_ui.inp_dest->value();
    std::string mode = auto_org ? "auto" : (dest.empty() ? "preserve" : "manual");

    std::string arr = "[";
    for (size_t i = 0; i < paths.size(); ++i) {
        if (i > 0) arr += ",";
        arr += json_escape(paths[i]);
    }
    arr += "]";

    std::string params = "{\"paths\":" + arr + ",\"mode\":" + json_escape(mode);
    if (mode == "manual") params += ",\"dest_folder\":" + json_escape(dest);
    params += "}";

    g_ui.prog->value(30);
    std::string resp = engine_call("import", params);
    g_ui.prog->value(100);
    if (json_get_bool(resp, "ok")) {
        long long n = json_get_int(resp, "imported_count");
        std::string msg = "Staged " + std::to_string(n) + " file(s) in persistent overlay";
        g_ui.lbl_status->copy_label(msg.c_str());
    } else {
        g_ui.lbl_status->copy_label(json_get_str(resp, "message", "Import failed").c_str());
    }
    refresh_ui();
}

// Drag-and-drop import target widget
class DropZone : public Fl_Box {
public:
    DropZone(int X, int Y, int W, int H)
        : Fl_Box(FL_BORDER_BOX, X, Y, W, H, "Drop files, folders, or .scs archives here\n(or click to browse)") {
        align(FL_ALIGN_CENTER | FL_ALIGN_INSIDE);
        color(FL_LIGHT2);
        labelsize(12);
    }

    int handle(int ev) override {
        switch (ev) {
            case FL_DND_ENTER:
            case FL_DND_DRAG:
            case FL_DND_RELEASE:
                return 1;
            case FL_PASTE: {
                std::string text(Fl::event_text(), Fl::event_length());
                std::vector<std::string> paths;
                std::istringstream iss(text);
                std::string line;
                while (std::getline(iss, line)) {
                    while (!line.empty() && (line.back() == '\r' || line.back() == '\n')) line.pop_back();
                    if (line.rfind("file://", 0) == 0) line = line.substr(7);
                    if (!line.empty()) paths.push_back(line);
                }
                if (paths.size() == 1 && paths[0].size() > 4 &&
                    paths[0].substr(paths[0].size() - 4) == ".scs") {
                    std::string r = engine_call("attach", "{\"archive_path\":" + json_escape(paths[0]) + "}");
                    g_ui.lbl_status->copy_label(
                        json_get_bool(r, "ok") ? "Attached .scs archive" : json_get_str(r, "message", "Attach failed").c_str());
                    refresh_ui();
                } else {
                    import_paths(paths);
                }
                return 1;
            }
            case FL_RELEASE: {
                Fl_Native_File_Chooser fc(Fl_Native_File_Chooser::BROWSE_MULTI_FILE);
                fc.title("Select files to stage onto disc");
                if (fc.show() == 0) {
                    std::vector<std::string> paths;
                    for (int i = 0; i < fc.count(); ++i) paths.emplace_back(fc.filename(i));
                    import_paths(paths);
                }
                return 1;
            }
            default:
                return Fl_Box::handle(ev);
        }
    }
};

static void cb_init(Fl_Widget *, void *) {
    const char *label = fl_input("Volume label for 8 cm 1.46 GB DVD-RW:", "Scriptosyne_8cm");
    if (!label) return;
    std::string r = engine_call("init", "{\"label\":" + json_escape(label) + ",\"media\":\"dvd-rw-8cm\"}");
    g_ui.lbl_status->copy_label(json_get_bool(r, "ok") ? "Initialized disc volume" : json_get_str(r, "message", "Init failed").c_str());
    refresh_ui();
}

static void cb_open_fm(Fl_Widget *, void *) {
    const char *home = std::getenv("HOME");
    std::string mnt = std::string(home ? home : "/tmp") + "/mnt/scriptosyne";
    mkdir(mnt.c_str(), 0700);
    std::string cmd = "xdg-open " + json_escape(mnt) + " >/dev/null 2>&1 &";
    int rc = std::system(cmd.c_str());
    (void)rc;
    g_ui.lbl_status->copy_label("Opened file manager (mount with `scs mount` or use Extract)");
}

static void cb_commit(Fl_Widget *, void *) {
    int ans = fl_choice(
        "Confirm optical disc recording?\n\nDisc: %s (%s)\nPending staged changes: %d\n\n"
        "A verified recovery image will be preserved before rewriting media.",
        "Cancel", "Record & Verify Disc", nullptr,
        g_disc_name.c_str(), g_disc_id.c_str(), g_pending_count);
    if (ans != 1) return;

    g_recording = true;
    g_ui.btn_eject->deactivate();
    g_ui.prog->value(50);
    std::string r = engine_call("commit", "{\"confirm_record\":true,\"mode\":\"auto\",\"backend\":\"linux\"}");
    g_recording = false;
    g_ui.btn_eject->activate();
    g_ui.prog->value(100);
    g_ui.lbl_status->copy_label(
        json_get_bool(r, "ok") ? "Recorded and verified bit-perfect" : json_get_str(r, "message", "Commit failed").c_str());
    refresh_ui();
}

static void cb_verify(Fl_Widget *, void *) {
    g_ui.prog->value(40);
    std::string r = engine_call("verify");
    g_ui.prog->value(100);
    g_ui.lbl_status->copy_label(
        json_get_bool(r, "ok") ? "Integrity verification passed" : json_get_str(r, "message", "Verification failed").c_str());
}

static void cb_recover(Fl_Widget *, void *) {
    std::string r = engine_call("recover");
    g_ui.lbl_status->copy_label(json_get_str(r, "action_taken", "Recovery checked").c_str());
    refresh_ui();
}

static void cb_eject(Fl_Widget *, void *) {
    if (g_recording) return;
    bool force = false;
    if (g_pending_count > 0) {
        int ans = fl_choice(
            "There are %d uncommitted staged change(s). Eject anyway?",
            "Keep Inserted", "Eject Anyway", nullptr, g_pending_count);
        if (ans != 1) return;
        force = true;
    }
    std::string r = engine_call("eject", std::string("{\"backend\":\"linux\",\"force\":") + (force ? "true}" : "false}"));
    g_ui.lbl_status->copy_label(
        json_get_bool(r, "ok") ? "Disc ejected safely" : json_get_str(r, "message", "Eject failed").c_str());
}

int main(int argc, char **argv) {
    const char *home = std::getenv("HOME");
    const char *env_ws = std::getenv("SCRIPTOSYNE_WORKSPACE");
    g_workspace = env_ws ? env_ws : (std::string(home ? home : ".") + "/.local/share/scriptosyne/volumes/default");

    Fl::scheme("gtk+");
    g_ui.win = new Fl_Window(430, 445, "Scriptosyne");

    new SymbolWidget(14, 12, 56, 42);
    g_ui.lbl_title = new Fl_Box(80, 12, 336, 22, "Scriptosyne");
    g_ui.lbl_title->align(FL_ALIGN_LEFT | FL_ALIGN_INSIDE);
    g_ui.lbl_title->labelfont(FL_BOLD);
    g_ui.lbl_title->labelsize(15);

    g_ui.lbl_sub = new Fl_Box(80, 34, 336, 18, "8 cm 1.46 GB DVD-RW");
    g_ui.lbl_sub->align(FL_ALIGN_LEFT | FL_ALIGN_INSIDE);
    g_ui.lbl_sub->labelsize(11);
    g_ui.lbl_sub->labelcolor(FL_DARK3);

    new DropZone(14, 64, 402, 80);

    g_ui.chk_auto = new Fl_Check_Button(14, 152, 402, 22, "Automatic file organization (Photographs, Documents, Software...)");
    g_ui.chk_auto->value(1);
    g_ui.chk_auto->labelsize(12);

    g_ui.inp_dest = new Fl_Input(130, 178, 286, 24, "Manual folder:");
    g_ui.inp_dest->labelsize(12);
    g_ui.inp_dest->textsize(12);

    g_ui.lbl_stats = new Fl_Box(FL_ENGRAVED_BOX, 14, 212, 402, 66, "Logical size: 0 B | Compressed: 0 B\nRemaining: 1.36 GiB | Savings: 0 B\nPending uncommitted changes: 0 staged");
    g_ui.lbl_stats->align(FL_ALIGN_LEFT | FL_ALIGN_INSIDE);
    g_ui.lbl_stats->labelsize(11);

    g_ui.lbl_status = new Fl_Box(14, 286, 402, 20, "Drop files or folders to stage onto disc");
    g_ui.lbl_status->align(FL_ALIGN_LEFT | FL_ALIGN_INSIDE);
    g_ui.lbl_status->labelsize(11);

    g_ui.prog = new Fl_Progress(14, 308, 402, 18);
    g_ui.prog->minimum(0);
    g_ui.prog->maximum(100);
    g_ui.prog->value(0);

    // 2x3 Primary controls
    auto *b1 = new Fl_Button(14, 340, 128, 34, "Initialize Disc");
    auto *b2 = new Fl_Button(151, 340, 128, 34, "Open in Files");
    g_ui.btn_commit = new Fl_Button(288, 340, 128, 34, "Commit Changes");
    auto *b4 = new Fl_Button(14, 384, 128, 34, "Verify Integrity");
    auto *b5 = new Fl_Button(151, 384, 128, 34, "Recover");
    g_ui.btn_eject = new Fl_Button(288, 384, 128, 34, "Eject");

    b1->callback(cb_init);
    b2->callback(cb_open_fm);
    g_ui.btn_commit->callback(cb_commit);
    b4->callback(cb_verify);
    b5->callback(cb_recover);
    g_ui.btn_eject->callback(cb_eject);

    g_ui.win->end();
    g_ui.win->show(1, argv);

    // Support double-clicking a .scs archive passed on argv[1]
    if (argc >= 2 && std::string(argv[1]).size() > 4) {
        std::string arg1(argv[1]);
        if (arg1.substr(arg1.size() - 4) == ".scs") {
            engine_call("attach", "{\"archive_path\":" + json_escape(arg1) + "}");
        }
    }

    refresh_ui();
    return Fl::run();
}
