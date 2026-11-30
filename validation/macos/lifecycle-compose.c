#define _DARWIN_C_SOURCE

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/file.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

static volatile sig_atomic_t stopping;

static void fail(const char *operation)
{
    perror(operation);
    exit(125);
}

static void on_signal(int signum)
{
    switch (signum) {
    case SIGUSR1:
        (void)write(STDOUT_FILENO, "received USR1\n", sizeof("received USR1\n") - 1);
        break;
    case SIGUSR2:
        (void)write(STDOUT_FILENO, "received USR2\n", sizeof("received USR2\n") - 1);
        break;
    case SIGINT:
        (void)write(STDOUT_FILENO, "received INT\n", sizeof("received INT\n") - 1);
        break;
    case SIGHUP:
        (void)write(STDOUT_FILENO, "received HUP\n", sizeof("received HUP\n") - 1);
        break;
    case SIGTERM:
        stopping = 1;
        break;
    }
}

static void install_handlers(void)
{
    struct sigaction action = {.sa_handler = on_signal};
    sigemptyset(&action.sa_mask);
    const int signals[] = {SIGTERM, SIGUSR1, SIGUSR2, SIGINT, SIGHUP};
    for (size_t i = 0; i < sizeof(signals) / sizeof(signals[0]); i++) {
        if (sigaction(signals[i], &action, NULL) != 0)
            fail("install fixture signal handlers");
    }
}

static void record_order(const char *event)
{
    FILE *file = fopen("data/order", "a");
    if (file == NULL || puts(event) == EOF || fprintf(file, "%s\n", event) < 0 || fclose(file) != 0)
        fail("record service order");
}

static void idle(void)
{
    while (!stopping)
        (void)poll(NULL, 0, 50);
}

static void serve(void)
{
    const char *descriptor = getenv("SHERT_LISTEN_FD");
    if (descriptor == NULL || atoi(descriptor) <= 2) {
        fputs("missing fixture relay listener\n", stderr);
        exit(125);
    }
    int listener = atoi(descriptor);
    struct pollfd fd = {.fd = listener, .events = POLLIN};
    record_order("web-started");
    fputs("web-stderr\n", stderr);
    while (!stopping) {
        int ready = poll(&fd, 1, 50);
        if (ready < 0 && errno != EINTR)
            fail("poll relay listener");
        if (ready <= 0)
            continue;
        int client = accept(listener, NULL, NULL);
        if (client < 0)
            fail("accept relay client");
        struct pollfd input = {.fd = client, .events = POLLIN};
        char request[2048];
        static const char response[] =
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nm53-ready!\n";
        if (poll(&input, 1, 500) > 0 && read(client, request, sizeof(request)) > 0)
            (void)write(client, response, sizeof(response) - 1);
        close(client);
    }
    record_order("web-stopped");
}

static void report_pids_and_wait(const char *path)
{
    pid_t child = fork();
    if (child < 0)
        fail("fork bounded fixture worker");
    if (child == 0) {
        alarm(30);
        for (;;)
            pause();
    }
    FILE *file = fopen(path, "wx");
    if (file == NULL || fprintf(file, "%d %d\n", getpid(), child) < 0 || fclose(file) != 0)
        fail("record fixture PIDs");
    for (unsigned line = 0; line < 384; ++line)
        puts("bounded fixture output which should not prevent timeout or process-group drain");
    fputs("fixture waiting for cancellation\n", stderr);
    for (;;)
        pause();
}

static int echo_input(void)
{
    char input[128];
    while (fgets(input, sizeof(input), stdin) != NULL)
        printf("input=%s", input);
    if (ferror(stdin))
        fail("read fixture stdin");
    fputs("input-eof\n", stderr);
    return 37;
}

static int bind_port(const char *port)
{
    struct sockaddr_in local = {
        .sin_len = sizeof(local),
        .sin_family = AF_INET,
        .sin_port = htons((unsigned short)atoi(port)),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    socklen_t length = sizeof(local);
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    int reuse = 1;
    if (fd < 0 || setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &reuse, sizeof(reuse)) != 0 ||
        bind(fd, (struct sockaddr *)&local, length) != 0 || listen(fd, 1) != 0 ||
        getsockname(fd, (struct sockaddr *)&local, &length) != 0)
        fail("bind fixture loopback port");
    printf("%u\n", ntohs(local.sin_port));
    close(fd);
    return 0;
}

static void hold_lock(const char *path)
{
    int fd = open(path, O_RDWR | O_NOFOLLOW);
    if (fd < 0 || flock(fd, LOCK_EX | LOCK_NB) != 0)
        fail("hold fixture action lock");
    alarm(35);
    puts("action lock held");
    for (;;)
        pause();
}

int main(int argc, char **argv)
{
    if (argc < 2)
        return 125;
    alarm(90);
    setvbuf(stdout, NULL, _IOLBF, 0);
    signal(SIGPIPE, SIG_IGN);
    const char *mode = argv[1];

    if (argc == 3 && strcmp(mode, "port") == 0)
        return bind_port(argv[2]);
    if (argc == 3 && strcmp(mode, "hold-lock") == 0)
        hold_lock(argv[2]);
    if (strcmp(mode, "clock") == 0) {
        struct timespec now;
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
            fail("read monotonic time");
        printf("%lld\n", (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000);
        return 0;
    }
    if (strcmp(mode, "ready") == 0) {
        if (access("data/ready", R_OK) == 0)
            return 0;
        fputs("dependency readiness marker is absent\n", stderr);
        return 1;
    }
    if (strcmp(mode, "unhealthy") == 0) {
        fputs("fixture reported unhealthy\n", stderr);
        return 1;
    }
    if (argc == 3 && strcmp(mode, "wait-group") == 0)
        report_pids_and_wait(argv[2]);
    if (argc == 4 && strcmp(mode, "exec") == 0) {
        printf("args=%s|%s\n", argv[2], argv[3]);
        return echo_input();
    }
    if (strcmp(mode, "attach") == 0)
        return echo_input();

    install_handlers();
    if (strcmp(mode, "dependency") == 0) {
        record_order("dependency-started");
        idle();
        record_order("dependency-stopped");
        return 0;
    }
    if (strcmp(mode, "serve") == 0) {
        serve();
        return 0;
    }
    if (strcmp(mode, "signal") == 0) {
        puts("signal-ready");
        idle();
        puts("received TERM");
        return 37;
    }
    fputs("unsupported M5.3 fixture command\n", stderr);
    return 125;
}
