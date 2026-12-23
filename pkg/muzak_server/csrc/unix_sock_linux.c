#define _GNU_SOURCE
#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/types.h>
#include <sys/un.h>
#include <unistd.h>

static int make_parent_dirs(const char *path) {
    char tmp[128];
    size_t len = strlen(path);
    if (len == 0 || len >= sizeof(tmp)) {
        return -1;
    }
    memcpy(tmp, path, len + 1);
    char *last_slash = strrchr(tmp, '/');
    if (!last_slash || last_slash == tmp) {
        return 0;
    }
    *last_slash = '\0';

    for (char *p = tmp + 1; *p; p++) {
        if (*p == '/') {
            *p = '\0';
            if (mkdir(tmp, 0700) != 0 && errno != EEXIST) {
                return -1;
            }
            *p = '/';
        }
    }
    if (mkdir(tmp, 0700) != 0 && errno != EEXIST) {
        return -1;
    }
    return 0;
}

static int send_all(int fd, const uint8_t *buf, size_t len) {
    size_t sent = 0;
    while (sent < len) {
        ssize_t n = send(fd, buf + sent, len - sent, MSG_NOSIGNAL);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (n == 0) {
            return -1;
        }
        sent += (size_t)n;
    }
    return 0;
}

static int64_t read_line_fd(int fd, uint8_t *out_buf, size_t out_cap) {
    size_t total = 0;
    while (total < out_cap) {
        uint8_t chunk[4096];
        size_t avail = out_cap - total;
        size_t to_read = avail < sizeof(chunk) ? avail : sizeof(chunk);
        ssize_t n = recv(fd, chunk, to_read, 0);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -4;
        }
        if (n == 0) {
            break;
        }
        const uint8_t *nl = (const uint8_t *)memchr(chunk, '\n', (size_t)n);
        if (nl) {
            size_t part = (size_t)(nl - chunk);
            if (part > 0) {
                memcpy(out_buf + total, chunk, part);
                total += part;
            }
            if (total > 0 && out_buf[total - 1] == '\r') {
                total -= 1;
            }
            return (int64_t)total;
        }
        memcpy(out_buf + total, chunk, (size_t)n);
        total += (size_t)n;
    }
    if (total == out_cap) {
        return -5;
    }
    if (total > 0 && out_buf[total - 1] == '\r') {
        total -= 1;
    }
    return (int64_t)total;
}

static void set_io_timeouts(int fd, int secs) {
    struct timeval tv;
    tv.tv_sec = secs;
    tv.tv_usec = 0;
    (void)setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
    (void)setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv));
}

static int fill_sockaddr(struct sockaddr_un *addr, const uint8_t *path_ptr, uint64_t path_len) {
    if (!path_ptr || path_len == 0 || path_len >= sizeof(addr->sun_path)) {
        return -1;
    }
    memset(addr, 0, sizeof(*addr));
    addr->sun_family = AF_UNIX;
    memcpy(addr->sun_path, path_ptr, (size_t)path_len);
    addr->sun_path[path_len] = '\0';
    return 0;
}

uint64_t muzak_unix_sock_start(const uint8_t *path_ptr, uint64_t path_len) {
    struct sockaddr_un addr;
    if (fill_sockaddr(&addr, path_ptr, path_len) != 0) {
        return 0;
    }

    (void)make_parent_dirs(addr.sun_path);

    struct stat st;
    if (lstat(addr.sun_path, &st) == 0) {
        if (S_ISSOCK(st.st_mode)) {
            if (unlink(addr.sun_path) != 0) {
                return 0;
            }
        } else {
            return 0;
        }
    }

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (fd < 0) {
        return 0;
    }

    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return 0;
    }

    if (chmod(addr.sun_path, 0600) != 0) {
        close(fd);
        unlink(addr.sun_path);
        return 0;
    }

    if (listen(fd, 32) != 0) {
        close(fd);
        unlink(addr.sun_path);
        return 0;
    }

    return (uint64_t)fd + 1u;
}

/* Polls server_handle for wait_ms. If a client connects and sends a line,
 * writes (client_fd + 1) to *out_client_handle, copies line into out_buf
 * (without trailing '\n'), and returns the line length (> 0).
 * Returns 0 if no client arrived within wait_ms, or < 0 on error.
 */
int64_t muzak_unix_sock_poll_accept_read(
    uint64_t server_handle,
    int64_t wait_ms,
    uint64_t *out_client_handle,
    uint8_t *out_buf,
    uint64_t out_cap
) {
    if (out_client_handle) {
        *out_client_handle = 0;
    }
    if (server_handle == 0 || !out_client_handle || !out_buf || out_cap == 0) {
        return -1;
    }

    int server_fd = (int)(server_handle - 1u);
    int timeout = 0;
    if (wait_ms > 0) {
        timeout = wait_ms > 60000 ? 60000 : (int)wait_ms;
    }

    struct pollfd pfd;
    pfd.fd = server_fd;
    pfd.events = POLLIN;
    pfd.revents = 0;

    int rc = poll(&pfd, 1, timeout);
    if (rc <= 0) {
        return 0;
    }
    if (!(pfd.revents & POLLIN)) {
        return 0;
    }

    int client_fd = accept4(server_fd, NULL, NULL, SOCK_CLOEXEC);
    if (client_fd < 0) {
        return 0;
    }

    set_io_timeouts(client_fd, 5);

    int64_t n = read_line_fd(client_fd, out_buf, (size_t)out_cap);
    if (n <= 0) {
        close(client_fd);
        return 0;
    }

    *out_client_handle = (uint64_t)client_fd + 1u;
    return n;
}

int64_t muzak_unix_sock_reply_close(
    uint64_t client_handle,
    const uint8_t *data,
    uint64_t len
) {
    if (client_handle == 0) {
        return -1;
    }
    int fd = (int)(client_handle - 1u);
    int rc = 0;
    if (data && len > 0) {
        if (send_all(fd, data, (size_t)len) != 0) {
            rc = -1;
        }
    }
    if (rc == 0) {
        const uint8_t nl = '\n';
        if (send_all(fd, &nl, 1) != 0) {
            rc = -1;
        }
    }
    close(fd);
    return rc;
}

void muzak_unix_sock_close_server(
    uint64_t server_handle,
    const uint8_t *path_ptr,
    uint64_t path_len
) {
    if (server_handle > 0) {
        int fd = (int)(server_handle - 1u);
        close(fd);
    }
    struct sockaddr_un addr;
    if (fill_sockaddr(&addr, path_ptr, path_len) == 0) {
        struct stat st;
        if (lstat(addr.sun_path, &st) == 0 && S_ISSOCK(st.st_mode)) {
            (void)unlink(addr.sun_path);
        }
    }
}

int64_t muzak_unix_sock_send_cmd(
    const uint8_t *path_ptr,
    uint64_t path_len,
    const uint8_t *req_ptr,
    uint64_t req_len,
    uint8_t *out_buf,
    uint64_t out_cap
) {
    struct sockaddr_un addr;
    if (fill_sockaddr(&addr, path_ptr, path_len) != 0 || !out_buf || out_cap == 0) {
        return -1;
    }

    int fd = socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
    if (fd < 0) {
        return -2;
    }

    set_io_timeouts(fd, 5);

    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return -2;
    }

    if (req_ptr && req_len > 0) {
        if (send_all(fd, req_ptr, (size_t)req_len) != 0) {
            close(fd);
            return -3;
        }
    }
    const uint8_t nl = '\n';
    if (send_all(fd, &nl, 1) != 0) {
        close(fd);
        return -3;
    }

    int64_t n = read_line_fd(fd, out_buf, (size_t)out_cap);
    close(fd);
    return n;
}
