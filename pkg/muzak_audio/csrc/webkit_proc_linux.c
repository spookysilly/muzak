#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

typedef struct {
    pid_t pid;
    int stdin_fd;
    int stdout_fd;
    char *read_buf;
    size_t read_len;
    size_t read_cap;
} MuzakLinuxProc;

static void set_cloexec(int fd) {
    int flags = fcntl(fd, F_GETFD);
    if (flags >= 0) {
        (void)fcntl(fd, F_SETFD, flags | FD_CLOEXEC);
    }
}

uint64_t muzak_linux_proc_spawn(const uint8_t *exe_path, uint64_t exe_len, uint64_t debug_stderr) {
    if (!exe_path || exe_len == 0 || exe_len > 4095) {
        return 0;
    }
    char path[4096];
    memcpy(path, exe_path, (size_t)exe_len);
    path[exe_len] = '\0';

    int in_pipe[2] = { -1, -1 };
    int out_pipe[2] = { -1, -1 };
    if (pipe(in_pipe) != 0) {
        return 0;
    }
    if (pipe(out_pipe) != 0) {
        close(in_pipe[0]);
        close(in_pipe[1]);
        return 0;
    }

    pid_t pid = fork();
    if (pid < 0) {
        close(in_pipe[0]); close(in_pipe[1]);
        close(out_pipe[0]); close(out_pipe[1]);
        return 0;
    }

    if (pid == 0) {
        dup2(in_pipe[0], STDIN_FILENO);
        dup2(out_pipe[1], STDOUT_FILENO);
        if (!debug_stderr) {
            int devnull = open("/dev/null", O_WRONLY);
            if (devnull >= 0) {
                dup2(devnull, STDERR_FILENO);
                close(devnull);
            }
        }
        close(in_pipe[0]); close(in_pipe[1]);
        close(out_pipe[0]); close(out_pipe[1]);
        char *argv[2] = { path, NULL };
        execv(path, argv);
        _exit(127);
    }

    close(in_pipe[0]);
    close(out_pipe[1]);
    set_cloexec(in_pipe[1]);
    set_cloexec(out_pipe[0]);

    int fl = fcntl(out_pipe[0], F_GETFL);
    if (fl >= 0) {
        (void)fcntl(out_pipe[0], F_SETFL, fl | O_NONBLOCK);
    }

    MuzakLinuxProc *proc = (MuzakLinuxProc *)calloc(1, sizeof(MuzakLinuxProc));
    if (!proc) {
        close(in_pipe[1]);
        close(out_pipe[0]);
        kill(pid, SIGTERM);
        waitpid(pid, NULL, 0);
        return 0;
    }
    proc->pid = pid;
    proc->stdin_fd = in_pipe[1];
    proc->stdout_fd = out_pipe[0];
    proc->read_cap = 8192;
    proc->read_buf = (char *)malloc(proc->read_cap);
    if (!proc->read_buf) {
        close(in_pipe[1]);
        close(out_pipe[0]);
        free(proc);
        kill(pid, SIGTERM);
        waitpid(pid, NULL, 0);
        return 0;
    }
    return (uint64_t)(uintptr_t)proc;
}

int64_t muzak_linux_proc_write_line(uint64_t handle, const uint8_t *data, uint64_t len) {
    MuzakLinuxProc *proc = (MuzakLinuxProc *)(uintptr_t)handle;
    if (!proc || proc->stdin_fd < 0 || (!data && len > 0)) {
        return -1;
    }
    signal(SIGPIPE, SIG_IGN);
    size_t sent = 0;
    while (sent < (size_t)len) {
        ssize_t n = write(proc->stdin_fd, data + sent, (size_t)len - sent);
        if (n < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        sent += (size_t)n;
    }
    const char nl = '\n';
    for (;;) {
        ssize_t n = write(proc->stdin_fd, &nl, 1);
        if (n == 1) break;
        if (n < 0 && errno == EINTR) continue;
        return -1;
    }
    return (int64_t)len;
}

/* Non-blocking or timed poll for one JSON line from helper stdout.
 * Returns:
 *   > 0 : line length copied into out_buf (without trailing '\n')
 *     0 : no complete line ready within wait_ms
 *    -1 : EOF / helper exited / error
 */
int64_t muzak_linux_proc_read_line(
    uint64_t handle,
    uint8_t *out_buf,
    uint64_t out_cap,
    int64_t wait_ms
) {
    MuzakLinuxProc *proc = (MuzakLinuxProc *)(uintptr_t)handle;
    if (!proc || proc->stdout_fd < 0 || !out_buf || out_cap == 0) {
        return -1;
    }

    for (;;) {
        char *nl = (char *)memchr(proc->read_buf, '\n', proc->read_len);
        if (nl) {
            size_t line_len = (size_t)(nl - proc->read_buf);
            size_t copy_len = line_len < (size_t)out_cap ? line_len : (size_t)out_cap;
            if (copy_len > 0) {
                memcpy(out_buf, proc->read_buf, copy_len);
            }
            size_t consume = line_len + 1;
            size_t rem = proc->read_len - consume;
            if (rem > 0) {
                memmove(proc->read_buf, proc->read_buf + consume, rem);
            }
            proc->read_len = rem;
            return (int64_t)copy_len;
        }

        if (proc->read_len + 4096 > proc->read_cap) {
            size_t next_cap = proc->read_cap * 2;
            if (next_cap > 4 * 1024 * 1024) {
                proc->read_len = 0;
                return -1;
            }
            char *grown = (char *)realloc(proc->read_buf, next_cap);
            if (!grown) return -1;
            proc->read_buf = grown;
            proc->read_cap = next_cap;
        }

        ssize_t n = read(proc->stdout_fd, proc->read_buf + proc->read_len, proc->read_cap - proc->read_len);
        if (n > 0) {
            proc->read_len += (size_t)n;
            continue;
        }
        if (n == 0) {
            return -1;
        }
        if (errno == EINTR) {
            continue;
        }
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            if (wait_ms <= 0) {
                return 0;
            }
            struct pollfd pfd;
            pfd.fd = proc->stdout_fd;
            pfd.events = POLLIN | POLLHUP | POLLERR;
            pfd.revents = 0;
            int rc = poll(&pfd, 1, (int)wait_ms);
            wait_ms = 0;
            if (rc > 0) {
                continue;
            }
            return 0;
        }
        return -1;
    }
}

void muzak_linux_proc_close(uint64_t handle) {
    MuzakLinuxProc *proc = (MuzakLinuxProc *)(uintptr_t)handle;
    if (!proc) return;
    if (proc->stdin_fd >= 0) {
        close(proc->stdin_fd);
        proc->stdin_fd = -1;
    }
    if (proc->stdout_fd >= 0) {
        close(proc->stdout_fd);
        proc->stdout_fd = -1;
    }
    if (proc->pid > 0) {
        int status = 0;
        for (int i = 0; i < 15; i++) {
            pid_t r = waitpid(proc->pid, &status, WNOHANG);
            if (r == proc->pid || r < 0) {
                proc->pid = 0;
                break;
            }
            struct timespec ts = { 0, 20 * 1000 * 1000 };
            nanosleep(&ts, NULL);
        }
        if (proc->pid > 0) {
            kill(proc->pid, SIGTERM);
            for (int i = 0; i < 10; i++) {
                pid_t r = waitpid(proc->pid, &status, WNOHANG);
                if (r == proc->pid || r < 0) {
                    proc->pid = 0;
                    break;
                }
                struct timespec ts = { 0, 20 * 1000 * 1000 };
                nanosleep(&ts, NULL);
            }
        }
        if (proc->pid > 0) {
            kill(proc->pid, SIGKILL);
            waitpid(proc->pid, &status, 0);
            proc->pid = 0;
        }
    }
    free(proc->read_buf);
    free(proc);
}
