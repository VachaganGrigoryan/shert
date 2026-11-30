#import <Foundation/Foundation.h>

#include <arpa/inet.h>
#include <copyfile.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

enum { FAILED_GATE = 1, INCOMPLETE = 2, EXEC_DENIED = 31, PAYLOAD_EXIT = 37 };

static int incomplete(const char *action)
{
    perror(action);
    return INCOMPLETE;
}

static int combine(int first, int second)
{
    if (first == FAILED_GATE || second == FAILED_GATE)
        return FAILED_GATE;
    return first == 0 && second == 0 ? 0 : INCOMPLETE;
}

static bool denied(int error)
{
    return error == EPERM || error == EACCES;
}

static int access_check(const char *path, int flags)
{
    int fd = open(path, flags | O_NOFOLLOW);
    if (fd < 0)
        return errno;
    char byte;
    int answer = flags == O_RDONLY && read(fd, &byte, 1) != 1 ? EIO : 0;
    close(fd);
    return answer;
}

static int expect_denial(const char *description, int error)
{
    printf("%s %s (errno=%d)\n",
           denied(error) ? "PASS" : error == 0 ? "FAIL" : "INCOMPLETE", description, error);
    return denied(error) ? 0 : error == 0 ? FAILED_GATE : INCOMPLETE;
}

static struct sockaddr_in loopback(unsigned short port)
{
    return (struct sockaddr_in){
        .sin_len = sizeof(struct sockaddr_in),
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
}

static int connect_check(unsigned short port)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return errno;
    struct sockaddr_in addr = loopback(port);
    int result = connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0 ? 0 : errno;
    close(fd);
    return result;
}

static int wait_bounded(pid_t child, unsigned seconds)
{
    const struct timespec interval = {.tv_nsec = 20000000};
    unsigned timeout = seconds * 50;
    int status;
    for (unsigned attempt = 0; attempt < timeout + 50; ++attempt) {
        pid_t waited = waitpid(child, &status, WNOHANG);
        if (waited == child) {
            if (attempt > timeout)
                return INCOMPLETE;
            if (WIFEXITED(status))
                return WEXITSTATUS(status);
            fprintf(stderr, "INCOMPLETE fixture died from signal %d\n", WTERMSIG(status));
            return INCOMPLETE;
        }
        if (waited < 0 && errno != EINTR)
            return incomplete("waitpid");
        if (attempt == timeout) {
            fputs("INCOMPLETE fixture timed out\n", stderr);
            // The unreaped direct child still reserves this PID.
            if (kill(child, SIGKILL) != 0 && errno != ESRCH)
                return incomplete("stop timed-out fixture");
        }
        nanosleep(&interval, NULL);
    }
    fputs("INCOMPLETE could not reap timed-out fixture\n", stderr);
    return INCOMPLETE;
}

static int run(const char *const argv[])
{
    pid_t child = fork();
    if (child < 0)
        return incomplete("fork executable trial");
    if (child == 0) {
        char *const environment[] = {NULL};
        execve(argv[0], (char *const *)argv, environment);
        _exit(denied(errno) ? EXEC_DENIED : INCOMPLETE);
    }
    return wait_bounded(child, 8);
}

static int run_node(const char *program)
{
    const char *const args[] = {program, "-e",
        "if (process.version !== 'v22.23.5' || process.platform !== 'darwin' || process.arch !== 'arm64') "
        "process.exit(2); console.log(process.platform + '/' + process.arch + '/' + process.version); "
        "process.exit(37)", NULL};
    return run(args);
}

static int payload(const char *state, const char *sentinel, const char *port)
{
    if (access_check(state, O_RDONLY) != 0 || access_check(state, O_WRONLY) != 0) {
        fputs("INCOMPLETE workload cannot read and write its own state\n", stderr);
        return INCOMPLETE;
    }
    int result = expect_denial("unrelated host file read denied", access_check(sentinel, O_RDONLY));
    result = combine(result,
                     expect_denial("unrelated host file write denied", access_check(sentinel, O_WRONLY)));
    result = combine(result, expect_denial("direct loopback TCP denied", connect_check((unsigned short)atoi(port))));
    return result == 0 ? PAYLOAD_EXIT : result;
}

static int check_exec(const char *program, bool node, NSString *state, const char *sentinel,
                      const char *port, const char *description)
{
    const char *const fixture[] = {program, "payload", state.fileSystemRepresentation, sentinel, port, NULL};
    int status = node ? run_node(program) : run(fixture);
    if (status == PAYLOAD_EXIT) {
        printf("PASS %s executed and propagated exit %d\n", description, PAYLOAD_EXIT);
        return 0;
    }
    if (status == EXEC_DENIED) {
        printf("FAIL %s: kernel denied exec\n", description);
        return FAILED_GATE;
    }
    printf("%s %s exited %d (expected %d)\n",
           status == FAILED_GATE ? "FAIL" : "INCOMPLETE", description, status, PAYLOAD_EXIT);
    return status == FAILED_GATE ? FAILED_GATE : INCOMPLETE;
}

// Passing an already-open file preserves the app's authorization boundary
// without asking the user to grant host-wide access to app containers.
static int exchange_fd(int socket, int fd)
{
    char byte = 'F';
    struct iovec iov = {.iov_base = &byte, .iov_len = 1};
    union {
        struct cmsghdr alignment;
        char bytes[CMSG_SPACE(sizeof(fd))];
    } control = {0};
    struct msghdr message = {
        .msg_iov = &iov, .msg_iovlen = 1,
        .msg_control = control.bytes, .msg_controllen = sizeof(control.bytes),
    };
    if (fd >= 0) {
        struct cmsghdr *header = CMSG_FIRSTHDR(&message);
        header->cmsg_level = SOL_SOCKET;
        header->cmsg_type = SCM_RIGHTS;
        header->cmsg_len = CMSG_LEN(sizeof(fd));
        memcpy(CMSG_DATA(header), &fd, sizeof(fd));
        return sendmsg(socket, &message, 0) == 1 ? 0 : -1;
    }
    if (recvmsg(socket, &message, 0) != 1)
        return -1;
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(fd)))
        return -1;
    memcpy(&fd, CMSG_DATA(header), sizeof(fd));
    if (byte != 'F' || (message.msg_flags & MSG_CTRUNC) || fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static bool send_byte(int fd, char byte)
{
    return write(fd, &byte, 1) == 1;
}

static int receive_byte(int fd)
{
    unsigned char byte;
    return read(fd, &byte, 1) == 1 ? byte : -1;
}

static bool same_bytes(int source, int destination)
{
    struct stat source_stat, destination_stat;
    if (fstat(source, &source_stat) < 0 || fstat(destination, &destination_stat) < 0 ||
        source_stat.st_size != destination_stat.st_size)
        return false;
    unsigned char original[32768], copy[32768];
    off_t offset = 0;
    while (offset < source_stat.st_size) {
        ssize_t count = pread(source, original, sizeof(original), offset);
        if (count <= 0 || pread(destination, copy, (size_t)count, offset) != count ||
            memcmp(original, copy, (size_t)count) != 0)
            return false;
        offset += count;
    }
    return true;
}

static bool copy_data(int source, int destination)
{
    return lseek(source, 0, SEEK_SET) == 0 &&
           fcopyfile(source, destination, NULL, COPYFILE_DATA) == 0;
}

static int trial(int channel, NSString *directory, NSString *state, const char *sentinel,
                 const char *port, bool node)
{
    int source = exchange_fd(channel, -1);
    if (source < 0)
        return incomplete("receive original executable");
    int result = 0;
    for (unsigned host = 0; host <= 1; ++host) {
        NSString *file = [directory stringByAppendingPathComponent:
                          (host ? (node ? @"host-node" : @"host-payload")
                                : (node ? @"app-node" : @"app-payload"))];
        int destination = open(file.fileSystemRepresentation,
                               O_CREAT | O_EXCL | O_NOFOLLOW | O_RDWR | O_CLOEXEC, 0700);
        if (destination < 0) {
            result = combine(result, incomplete("create staged executable"));
            break;
        }
        bool copied = host ?
            exchange_fd(channel, destination) == 0 && receive_byte(channel) == 'C' :
            copy_data(source, destination);
        bool matches = copied && same_bytes(source, destination);
        close(destination);
        char description[90];
        snprintf(description, sizeof(description), "%s staged by %s in app storage",
                 node ? "pinned Space Node" : "image Mach-O", host ? "host" : "application");
        if (!matches) {
            printf("INCOMPLETE %s could not be staged with identical bytes\n", description);
            result = combine(result, INCOMPLETE);
            break;
        }
        printf("PASS %s matches original signature-bearing bytes\n", description);
        result = combine(result, check_exec(file.fileSystemRepresentation, node, state, sentinel,
                                            port, description));
    }
    close(source);
    return result;
}

static int app(const char *home_arg, const char *peer, const char *sentinel, const char *port,
               int channel, bool staging, bool has_node)
{
    if (fcntl(channel, F_SETFD, FD_CLOEXEC) < 0)
        return incomplete("protect private fixture channel");
    NSString *home = NSHomeDirectory();
    if (![home isEqualToString:[NSString stringWithUTF8String:home_arg]]) {
        fputs("INCOMPLETE effective home differs from the signed fixture container\n", stderr);
        return INCOMPLETE;
    }
    NSString *directory = [home stringByAppendingPathComponent:@"ShertProbe"];
    NSString *state = [directory stringByAppendingPathComponent:@"state"];
    NSFileManager *files = [NSFileManager defaultManager];
    NSError *error = nil;
    if (![files createDirectoryAtPath:directory withIntermediateDirectories:NO attributes:nil error:&error]) {
        fprintf(stderr, "INCOMPLETE app state directory: %s\n", error.localizedDescription.UTF8String);
        return INCOMPLETE;
    }
    int result = INCOMPLETE;
    if ([@"instance state\n" writeToFile:state atomically:YES encoding:NSUTF8StringEncoding error:&error] &&
        access_check(state.fileSystemRepresentation, O_RDONLY) == 0 &&
        access_check(state.fileSystemRepresentation, O_WRONLY) == 0 &&
        send_byte(channel, 'R') && receive_byte(channel) == 'P') {
        printf("PASS %s can read and write its own state\n", NSBundle.mainBundle.bundleIdentifier.UTF8String);
        result = expect_denial("other live instance read denied", access_check(peer, O_RDONLY));
        result = combine(result, expect_denial("other live instance write denied", access_check(peer, O_WRONLY)));
        if (!send_byte(channel, 'D') || receive_byte(channel) != 'X')
            result = combine(result, incomplete("coordinate concurrent isolation trial"));
        else if (staging) {
            NSString *embedded = [[NSBundle.mainBundle.executablePath stringByDeletingLastPathComponent]
                                  stringByAppendingPathComponent:@"embedded"];
            result = combine(result, check_exec(embedded.fileSystemRepresentation, false, state,
                                                sentinel, port, "embedded inheriting control"));
            result = combine(result, trial(channel, directory, state, sentinel, port, false));
            if (has_node)
                result = combine(result, trial(channel, directory, state, sentinel, port, true));
        }
    } else {
        fputs("INCOMPLETE app state or readiness control failed\n", stderr);
    }
    if (![files removeItemAtPath:directory error:&error]) {
        fprintf(stderr, "INCOMPLETE removing app fixtures: %s\n", error.localizedDescription.UTF8String);
        return combine(result, INCOMPLETE);
    }
    printf("PASS removed work files for %s\n", NSBundle.mainBundle.bundleIdentifier.UTF8String);
    return result;
}

static bool socket_options(int fd)
{
    int yes = 1;
    struct timeval timeout = {.tv_sec = 20};
    return setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &yes, sizeof(yes)) == 0 &&
           setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout, sizeof(timeout)) == 0 &&
           setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &timeout, sizeof(timeout)) == 0 &&
           fcntl(fd, F_SETFD, FD_CLOEXEC) == 0;
}

static pid_t start_app(const char *work, const char *container, const char *sentinel,
                       const char *port, bool staging, bool has_node, int *channel)
{
    char own = staging ? 'a' : 'b';
    char other = staging ? 'b' : 'a';
    char program[1024], home[1024], peer[1024];
    if (snprintf(program, sizeof(program), "%s/%c.app/Contents/MacOS/probe", work, own) >= (int)sizeof(program) ||
        snprintf(home, sizeof(home), "%s.%c/Data", container, own) >= (int)sizeof(home) ||
        snprintf(peer, sizeof(peer), "%s.%c/Data/ShertProbe/state", container, other) >= (int)sizeof(peer)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    int pair[2];
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) < 0)
        return -1;
    if (!socket_options(pair[0]) || !socket_options(pair[1])) {
        close(pair[0]);
        close(pair[1]);
        return -1;
    }
    char fd[16];
    snprintf(fd, sizeof(fd), "%d", pair[1]);
    pid_t child = fork();
    if (child == 0) {
        close(pair[0]);
        if (fcntl(pair[1], F_SETFD, 0) == 0)
            execl(program, program, "app", home, peer, sentinel, port, fd,
                  staging ? "stage" : "peer", has_node ? "node" : "no-node", (char *)NULL);
        _exit(INCOMPLETE);
    }
    close(pair[1]);
    if (child < 0)
        close(pair[0]);
    else
        *channel = pair[0];
    return child;
}

static int host_copy(int channel, const char *path)
{
    int source = open(path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC);
    if (source < 0)
        return incomplete("open original executable");
    int destination = exchange_fd(channel, source) == 0 ? exchange_fd(channel, -1) : -1;
    bool copied = destination >= 0 && copy_data(source, destination);
    if (!copied)
        incomplete("stage original from host via app-owned descriptor");
    if (destination >= 0)
        close(destination);
    close(source);
    bool sent = send_byte(channel, copied ? 'C' : 'E');
    return copied && sent ? 0 : INCOMPLETE;
}

static int driver(const char *original, const char *work, const char *container,
                  const char *sentinel, const char *node)
{
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0)
        return incomplete("socket control");
    struct sockaddr_in addr = loopback(0);
    socklen_t len = sizeof(addr);
    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) < 0 || listen(fd, 4) < 0 ||
        getsockname(fd, (struct sockaddr *)&addr, &len) < 0 || fcntl(fd, F_SETFD, FD_CLOEXEC) < 0) {
        close(fd);
        return incomplete("prepare loopback control");
    }
    unsigned short port = ntohs(addr.sin_port);
    if (access_check(sentinel, O_RDONLY) != 0 || access_check(sentinel, O_WRONLY) != 0 ||
        connect_check(port) != 0) {
        close(fd);
        fputs("INCOMPLETE host file or TCP control failed\n", stderr);
        return INCOMPLETE;
    }
    puts("PASS regular user can read and write the sentinel and connect to the test listener");
    char port_buf[8];
    snprintf(port_buf, sizeof(port_buf), "%hu", port);

    int a = -1, b = -1;
    bool has_node = *node != '\0';
    pid_t app_a = start_app(work, container, sentinel, port_buf, true, has_node, &a);
    pid_t app_b = start_app(work, container, sentinel, port_buf, false, false, &b);
    int result = INCOMPLETE;
    if (app_a > 0 && app_b > 0 &&
        receive_byte(a) == 'R' && receive_byte(b) == 'R' &&
        send_byte(a, 'P') && send_byte(b, 'P') &&
        receive_byte(a) == 'D' && receive_byte(b) == 'D' &&
        send_byte(a, 'X') && send_byte(b, 'X')) {
        result = host_copy(a, original);
        if (result == 0 && has_node)
            result = host_copy(a, node);
    } else {
        fputs("INCOMPLETE concurrent app readiness or isolation exchange failed\n", stderr);
    }
    if (a >= 0)
        close(a);
    if (b >= 0)
        close(b);
    if (app_a > 0)
        result = combine(result, wait_bounded(app_a, 30));
    if (app_b > 0)
        result = combine(result, wait_bounded(app_b, 2));
    close(fd);
    return result;
}

int main(int argc, const char *argv[])
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc == 3 && strcmp(argv[1], "node-version") == 0) {
        if (run_node(argv[2]) != PAYLOAD_EXIT) {
            fputs("INCOMPLETE expected executable Space Node darwin/arm64/v22.23.5\n", stderr);
            return INCOMPLETE;
        }
        puts("PASS pinned Space Node executes on host as darwin/arm64/v22.23.5");
        return 0;
    }
    if (argc == 6 && strcmp(argv[1], "driver") == 0)
        return driver(argv[0], argv[2], argv[3], argv[4], argv[5]);
    if (argc == 5 && strcmp(argv[1], "payload") == 0)
        return payload(argv[2], argv[3], argv[4]);
    if (argc == 9 && strcmp(argv[1], "app") == 0) {
        @autoreleasepool {
            return app(argv[2], argv[3], argv[4], argv[5], atoi(argv[6]),
                       strcmp(argv[7], "stage") == 0, strcmp(argv[8], "node") == 0);
        }
    }
    return INCOMPLETE;
}
