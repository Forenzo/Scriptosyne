/*
 * scs_fuse.c — Thin native macFUSE / libfuse2 bridge for Scriptosyne.
 *
 * Exposes a Scriptosyne persistent writable overlay as an ordinary read/write
 * volume in macOS Finder (via macFUSE) or Linux (via libfuse2).
 *
 * All storage, deduplication, COW single-file reads, WAL persistence, and
 * optical capacity calculations are delegated over stdio JSON-RPC to
 * `scs --workspace <DIR> fuse-worker`, keeping this C shim minimal and auditable.
 *
 * Build on macOS (Apple Silicon ARM64 with macFUSE):
 *   cc -O2 -Wall -Wextra -DFUSE_USE_VERSION=26 \
 *      -I/usr/local/include/fuse -L/usr/local/lib \
 *      fuse/scs_fuse.c -lfuse -lpthread -o target/release/scs-mount-fuse
 *
 * Build on Linux (libfuse2):
 *   cc -O2 -Wall -Wextra -DFUSE_USE_VERSION=26 \
 *      $(pkg-config fuse --cflags) fuse/scs_fuse.c $(pkg-config fuse --libs) \
 *      -lpthread -o target/release/scs-mount-fuse
 */

#define FUSE_USE_VERSION 26

#include <errno.h>
#include <fcntl.h>
#include <fuse.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/statvfs.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static FILE *worker_in = NULL;
static FILE *worker_out = NULL;
static pid_t worker_pid = -1;
static pthread_mutex_t ipc_lock = PTHREAD_MUTEX_INITIALIZER;

static void write_json_escaped(FILE *f, const char *s) {
    fputc('"', f);
    for (; *s; s++) {
        unsigned char c = (unsigned char)*s;
        if (c == '"' || c == '\\') {
            fputc('\\', f);
            fputc(c, f);
        } else if (c == '\n') {
            fputs("\\n", f);
        } else if (c == '\r') {
            fputs("\\r", f);
        } else if (c == '\t') {
            fputs("\\t", f);
        } else {
            fputc(c, f);
        }
    }
    fputc('"', f);
}

static char *read_worker_line(void) {
    size_t cap = 4096;
    size_t len = 0;
    char *buf = malloc(cap);
    if (!buf) return NULL;
    int ch;
    while ((ch = fgetc(worker_out)) != EOF) {
        if (len + 2 >= cap) {
            cap *= 2;
            char *next = realloc(buf, cap);
            if (!next) {
                free(buf);
                return NULL;
            }
            buf = next;
        }
        buf[len++] = (char)ch;
        if (ch == '\n') break;
    }
    if (len == 0 && ch == EOF) {
        free(buf);
        return NULL;
    }
    buf[len] = '\0';
    return buf;
}

static int json_is_ok(const char *json) {
    return strstr(json, "\"ok\":true") != NULL;
}

static int json_get_int(const char *json, const char *key, long long *out) {
    char pat[128];
    snprintf(pat, sizeof(pat), "\"%s\":", key);
    const char *p = strstr(json, pat);
    if (!p) return 0;
    p += strlen(pat);
    char *end = NULL;
    *out = strtoll(p, &end, 10);
    return end != p;
}

static int json_get_str(const char *json, const char *key, char *out, size_t out_cap) {
    char pat[128];
    snprintf(pat, sizeof(pat), "\"%s\":\"", key);
    const char *p = strstr(json, pat);
    if (!p) return 0;
    p += strlen(pat);
    size_t i = 0;
    while (*p && *p != '"' && i + 1 < out_cap) {
        if (*p == '\\' && p[1]) {
            p++;
        }
        out[i++] = *p++;
    }
    out[i] = '\0';
    return 1;
}

static int json_errno(const char *json) {
    long long e = EIO;
    if (json_get_int(json, "errno", &e) && e > 0) {
        return -(int)e;
    }
    return -EIO;
}

static int hex_val(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return c - 'a' + 10;
    if (c >= 'A' && c <= 'F') return c - 'A' + 10;
    return -1;
}

static int start_worker(void) {
    const char *scs_bin = getenv("SCS_BIN");
    const char *ro_archive = getenv("SCS_READONLY_ARCHIVE");
    const char *cache_mb = getenv("SCS_CACHE_MB");
    const char *workspace = getenv("SCS_WORKSPACE");
    if (!scs_bin || (!ro_archive && !workspace)) {
        fprintf(stderr, "scs-mount-fuse: SCS_BIN and either SCS_READONLY_ARCHIVE or SCS_WORKSPACE must be set\n");
        return -1;
    }
    int to_child[2], from_child[2];
    if (pipe(to_child) != 0 || pipe(from_child) != 0) {
        return -1;
    }
    worker_pid = fork();
    if (worker_pid < 0) return -1;
    if (worker_pid == 0) {
        dup2(to_child[0], STDIN_FILENO);
        dup2(from_child[1], STDOUT_FILENO);
        close(to_child[0]);
        close(to_child[1]);
        close(from_child[0]);
        close(from_child[1]);
        if (ro_archive) {
            execlp(scs_bin, scs_bin, "fuse-worker-ro", ro_archive,
                   "--cache-mb", cache_mb ? cache_mb : "64", (char *)NULL);
        } else {
            execlp(scs_bin, scs_bin, "--workspace", workspace, "fuse-worker", (char *)NULL);
        }
        _exit(127);
    }
    close(to_child[0]);
    close(from_child[1]);
    worker_in = fdopen(to_child[1], "w");
    worker_out = fdopen(from_child[0], "r");
    if (!worker_in || !worker_out) return -1;
    return 0;
}

static int scs_getattr(const char *path, struct stat *st) {
    memset(st, 0, sizeof(*st));
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"getattr\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;

    int rc = 0;
    if (!json_is_ok(resp)) {
        rc = json_errno(resp);
    } else {
        char kind[16] = {0};
        long long size = 0, mtime = 0;
        json_get_str(resp, "kind", kind, sizeof(kind));
        json_get_int(resp, "size", &size);
        json_get_int(resp, "mtime", &mtime);
        st->st_uid = getuid();
        st->st_gid = getgid();
        st->st_mtime = (time_t)mtime;
        st->st_atime = (time_t)mtime;
        st->st_ctime = (time_t)mtime;
        if (strcmp(kind, "dir") == 0) {
            st->st_mode = S_IFDIR | 0755;
            st->st_nlink = 2;
        } else {
            st->st_mode = S_IFREG | 0644;
            st->st_nlink = 1;
            st->st_size = (off_t)size;
        }
    }
    free(resp);
    return rc;
}

static int scs_readdir(const char *path, void *buf, fuse_fill_dir_t filler,
                       off_t offset, struct fuse_file_info *fi) {
    (void)offset;
    (void)fi;
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"readdir\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;

    if (!json_is_ok(resp)) {
        int rc = json_errno(resp);
        free(resp);
        return rc;
    }

    filler(buf, ".", NULL, 0);
    filler(buf, "..", NULL, 0);

    const char *p = strstr(resp, "\"entries\":[");
    if (p) {
        p += strlen("\"entries\":[");
        while (*p && *p != ']') {
            while (*p == ' ' || *p == ',') p++;
            if (*p != '"') break;
            p++;
            char name[1024];
            size_t i = 0;
            while (*p && *p != '"' && i + 1 < sizeof(name)) {
                if (*p == '\\' && p[1]) p++;
                name[i++] = *p++;
            }
            name[i] = '\0';
            if (*p == '"') p++;
            if (i > 0) filler(buf, name, NULL, 0);
        }
    }
    free(resp);
    return 0;
}

static int scs_open(const char *path, struct fuse_file_info *fi) {
    (void)fi;
    struct stat st;
    int rc = scs_getattr(path, &st);
    if (rc != 0) return rc;
    if (S_ISDIR(st.st_mode)) return -EISDIR;
    return 0;
}

static int scs_read(const char *path, char *buf, size_t size, off_t offset,
                    struct fuse_file_info *fi) {
    (void)fi;
    pthread_mutex_lock(&ipc_lock);
    fprintf(worker_in, "{\"op\":\"read\",\"path\":");
    write_json_escaped(worker_in, path);
    fprintf(worker_in, ",\"offset\":%lld,\"size\":%zu}\n", (long long)offset, size);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;

    if (!json_is_ok(resp)) {
        int rc = json_errno(resp);
        free(resp);
        return rc;
    }
    const char *p = strstr(resp, "\"data_hex\":\"");
    if (!p) {
        free(resp);
        return 0;
    }
    p += strlen("\"data_hex\":\"");
    size_t out_len = 0;
    while (p[0] && p[0] != '"' && p[1] && p[1] != '"' && out_len < size) {
        int hi = hex_val(p[0]);
        int lo = hex_val(p[1]);
        if (hi < 0 || lo < 0) break;
        buf[out_len++] = (char)((hi << 4) | lo);
        p += 2;
    }
    free(resp);
    return (int)out_len;
}

static int scs_create(const char *path, mode_t mode, struct fuse_file_info *fi) {
    (void)mode;
    (void)fi;
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"create\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_write(const char *path, const char *buf, size_t size, off_t offset,
                     struct fuse_file_info *fi) {
    (void)fi;
    static const char HEX[] = "0123456789abcdef";
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"write\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fprintf(worker_in, ",\"offset\":%lld,\"data_hex\":\"", (long long)offset);
    for (size_t i = 0; i < size; i++) {
        unsigned char b = (unsigned char)buf[i];
        fputc(HEX[b >> 4], worker_in);
        fputc(HEX[b & 0x0f], worker_in);
    }
    fputs("\"}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = 0;
    if (!json_is_ok(resp)) {
        rc = json_errno(resp);
    } else {
        long long w = (long long)size;
        json_get_int(resp, "written", &w);
        rc = (int)w;
    }
    free(resp);
    return rc;
}

static int scs_truncate(const char *path, off_t size) {
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"truncate\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fprintf(worker_in, ",\"size\":%lld}\n", (long long)size);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_mkdir(const char *path, mode_t mode) {
    (void)mode;
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"mkdir\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_unlink(const char *path) {
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"unlink\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_rmdir(const char *path) {
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"rmdir\",\"path\":", worker_in);
    write_json_escaped(worker_in, path);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_rename(const char *from, const char *to) {
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"rename\",\"from\":", worker_in);
    write_json_escaped(worker_in, from);
    fputs(",\"to\":", worker_in);
    write_json_escaped(worker_in, to);
    fputs("}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;
    int rc = json_is_ok(resp) ? 0 : json_errno(resp);
    free(resp);
    return rc;
}

static int scs_utimens(const char *path, const struct timespec tv[2]) {
    (void)path;
    (void)tv;
    return 0;
}

static int scs_statfs(const char *path, struct statvfs *st) {
    (void)path;
    memset(st, 0, sizeof(*st));
    pthread_mutex_lock(&ipc_lock);
    fputs("{\"op\":\"statfs\"}\n", worker_in);
    fflush(worker_in);
    char *resp = read_worker_line();
    pthread_mutex_unlock(&ipc_lock);
    if (!resp) return -EIO;

    if (!json_is_ok(resp)) {
        int rc = json_errno(resp);
        free(resp);
        return rc;
    }
    long long bsize = 2048, blocks = 0, bfree = 0, bavail = 0;
    json_get_int(resp, "bsize", &bsize);
    json_get_int(resp, "blocks", &blocks);
    json_get_int(resp, "bfree", &bfree);
    json_get_int(resp, "bavail", &bavail);
    st->f_bsize = (unsigned long)bsize;
    st->f_frsize = (unsigned long)bsize;
    st->f_blocks = (fsblkcnt_t)blocks;
    st->f_bfree = (fsblkcnt_t)bfree;
    st->f_bavail = (fsblkcnt_t)bavail;
    st->f_namemax = 255;
    free(resp);
    return 0;
}

static struct fuse_operations scs_ops = {
    .getattr = scs_getattr,
    .readdir = scs_readdir,
    .open = scs_open,
    .read = scs_read,
    .create = scs_create,
    .write = scs_write,
    .truncate = scs_truncate,
    .mkdir = scs_mkdir,
    .unlink = scs_unlink,
    .rmdir = scs_rmdir,
    .rename = scs_rename,
    .utimens = scs_utimens,
    .statfs = scs_statfs,
};

int main(int argc, char *argv[]) {
    if (start_worker() != 0) {
        fprintf(stderr, "scs-mount-fuse: failed to start Rust fuse-worker\n");
        return 1;
    }
    int rc = fuse_main(argc, argv, &scs_ops, NULL);
    if (worker_in) fclose(worker_in);
    if (worker_out) fclose(worker_out);
    if (worker_pid > 0) waitpid(worker_pid, NULL, 0);
    return rc;
}
