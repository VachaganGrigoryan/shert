#define _POSIX_C_SOURCE 200809L
#ifdef __APPLE__
#define _DARWIN_C_SOURCE
#endif

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#ifdef __APPLE__
#include <sys/sysctl.h>
#endif
#include <sys/utsname.h>
#include <sys/wait.h>
#include <unistd.h>

static void fail(const char *operation)
{
    fprintf(stderr, "%s: %s\n", operation, strerror(errno));
    exit(125);
}

static int number(const char *text, int minimum, int maximum)
{
    char *end;
    errno = 0;
    long value = strtol(text, &end, 10);
    if (errno || end == text || *end || value < minimum || value > maximum) {
        fprintf(stderr, "invalid fixture number: %s\n", text);
        exit(125);
    }
    return (int)value;
}

static void say(void)
{
#ifdef __APPLE__
    // uname also reads host-name and kernel-version sysctls. The fixture
    // only needs the two values allowed by the Darwin workload policy.
    char os[64], machine[64];
    size_t os_size = sizeof(os), machine_size = sizeof(machine);
    if (sysctlbyname("kern.ostype", os, &os_size, NULL, 0) != 0 ||
        sysctlbyname("hw.machine", machine, &machine_size, NULL, 0) != 0)
        fail("sysctl Darwin identity");
    printf("hello from %s %s\n", os, machine);
#else
    struct utsname identity;
    if (uname(&identity) != 0)
        fail("uname");
    printf("hello from %s %s\n", identity.sysname, identity.machine);
#endif
    fprintf(stderr, "hello stderr\n");
}

static int child_status(const char *program)
{
    pid_t child = fork();
    if (child == -1)
        fail("fork");
    if (child == 0) {
        execl(program, program, "say", "37", (char *)NULL);
        fail("exec");
    }
    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited == -1 && errno == EINTR);
    if (waited != child)
        fail("waitpid");
    return WIFEXITED(status) ? WEXITSTATUS(status) : 125;
}

static void private_state(void)
{
    const char *home = getenv("HOME");
    char path[PATH_MAX];
    int length = home == NULL ? -1
        : snprintf(path, sizeof(path), "%s/shert-smoke-state", home);
    if (length < 0 || (size_t)length >= sizeof(path)) {
        fputs("fixture has no usable HOME\n", stderr);
        exit(125);
    }
    const char data[] = "owned state\n";
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    if (fd < 0 || write(fd, data, sizeof(data) - 1) != sizeof(data) - 1 ||
        close(fd) != 0)
        fail("write own container state");
    puts(path);
}

static void deny_file(const char *path)
{
    int fd = open(path, O_RDONLY);
    if (fd < 0 && (errno == EPERM || errno == EACCES))
        return;
    if (fd >= 0)
        close(fd);
    fputs("fixture expected an access denial for the file\n", stderr);
    exit(125);
}

static void deny_fd(const char *descriptor)
{
    int fd = number(descriptor, 3, INT_MAX);
    if (fcntl(fd, F_GETFD) == -1 && errno == EBADF)
        return;
    fputs("fixture inherited an unapproved descriptor\n", stderr);
    exit(125);
}

static void launch_with_high_fd(char **args)
{
    const int descriptor = 256;
    struct rlimit limits;
    if (getrlimit(RLIMIT_NOFILE, &limits) != 0)
        fail("read fixture descriptor limit");
    if (limits.rlim_cur <= descriptor) {
        limits.rlim_cur = descriptor + 1;
        if (setrlimit(RLIMIT_NOFILE, &limits) != 0)
            fail("raise fixture descriptor limit");
    }
    int sentinel = open(args[0], O_RDONLY);
    if (sentinel < 0 || dup2(sentinel, descriptor) != descriptor ||
        fcntl(descriptor, F_SETFD, 0) != 0)
        fail("stage fixture descriptor 256");
    if (sentinel != descriptor)
        close(sentinel);

    limits.rlim_cur = 128;
    if (setrlimit(RLIMIT_NOFILE, &limits) != 0)
        fail("lower fixture descriptor limit");
    execv(args[1], &args[1]);
    fail("exec fixture launcher");
}

static struct sockaddr_in loopback(unsigned short port)
{
    struct sockaddr_in address = {0};
    address.sin_family = AF_INET;
    if (inet_pton(AF_INET, "127.0.0.1", &address.sin_addr) != 1)
        fail("set loopback address");
    address.sin_port = htons(port);
    return address;
}

static void tcp_control(void)
{
    int socket_fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in local = loopback(0);
    socklen_t size = sizeof(local);
    if (socket_fd < 0 ||
        bind(socket_fd, (struct sockaddr *)&local, size) != 0 ||
        listen(socket_fd, 4) != 0 ||
        getsockname(socket_fd, (struct sockaddr *)&local, &size) != 0)
        fail("start host TCP control");
    printf("%u\n", ntohs(local.sin_port));
    char stop;
    if (read(STDIN_FILENO, &stop, 1) != 0) {
        fputs("expected EOF on host TCP control\n", stderr);
        exit(125);
    }
    close(socket_fd);
}

static void tcp_connect(const char *port, int confined)
{
    struct sockaddr_in target = loopback((unsigned short)number(port, 1, 65535));
    int socket_fd = socket(AF_INET, SOCK_STREAM, 0);
    int result = socket_fd < 0 ? -1
        : connect(socket_fd, (struct sockaddr *)&target, sizeof(target));
    if (!(confined ? result == -1 && (errno == EPERM || errno == EACCES)
                   : result == 0))
        fail(confined ? "fixture expected TCP access denied" : "host TCP control connect");
    if (socket_fd >= 0)
        close(socket_fd);
}

static void serve(void)
{
    const char *configured = getenv("SHERT_LISTEN_FD");
    if (configured == NULL) {
        fputs("SHERT_LISTEN_FD is required\n", stderr);
        exit(125);
    }
    int listener = number(configured, 3, INT_MAX);
    say();
    for (;;) {
        int client = accept(listener, NULL, NULL);
        if (client < 0) {
            if (errno == EINTR)
                continue;
            fail("accept");
        }
        char request[1024];
        static const char response[] =
            "HTTP/1.1 200 OK\r\nContent-Length: 17\r\nConnection: close\r\n\r\n"
            "hello from Shert\n";
        if (read(client, request, sizeof(request)) > 0) {
            size_t sent = 0;
            while (sent < sizeof(response) - 1) {
                ssize_t count = write(client, response + sent, sizeof(response) - 1 - sent);
                if (count < 0 && errno == EINTR)
                    continue;
                if (count <= 0)
                    break;
                sent += (size_t)count;
            }
        }
        close(client);
    }
}

int main(int argc, char **argv)
{
    alarm(25);
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc == 1 || strcmp(argv[1], "say") == 0) {
        say();
        return argc > 2 ? number(argv[2], 0, 125) : 0;
    }
    if (strcmp(argv[1], "wait") == 0) {
        say();
        for (;;)
            pause();
    }
    if (strcmp(argv[1], "fork") == 0)
        return child_status(argv[0]);
    if (strcmp(argv[1], "state") == 0) {
        private_state();
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "deny-file") == 0) {
        deny_file(argv[2]);
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "deny-fd") == 0) {
        deny_fd(argv[2]);
        return 0;
    }
    if (argc >= 4 && strcmp(argv[1], "launch-high-fd") == 0)
        launch_with_high_fd(&argv[2]);
    if (strcmp(argv[1], "listen-control") == 0) {
        tcp_control();
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "connect-control") == 0) {
        tcp_connect(argv[2], 0);
        return 0;
    }
    if (argc == 3 && strcmp(argv[1], "deny-tcp") == 0) {
        tcp_connect(argv[2], 1);
        return 0;
    }
    if (strcmp(argv[1], "serve") == 0)
        serve();
    fputs("unsupported smoke fixture command\n", stderr);
    return 125;
}
