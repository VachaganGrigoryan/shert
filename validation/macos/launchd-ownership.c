#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

extern char **environ;

enum { FAILED_GATE = 1, INCOMPLETE = 2 };

static int child_status(pid_t child)
{
    if (child < 0)
        return INCOMPLETE;
    int status;
    pid_t waited;
    do {
        waited = waitpid(child, &status, 0);
    } while (waited < 0 && errno == EINTR);
    return waited == child && WIFEXITED(status) ? WEXITSTATUS(status) : INCOMPLETE;
}

static int check_group_change(bool session)
{
    pid_t child = fork();
    if (child != 0)
        return child_status(child);

    int result = session ? setsid() : setpgid(0, 0);
    int error = errno;
    printf("%s result=%d errno=%d pid=%d pgid=%d\n",
           session ? "setsid" : "setpgid", result, result < 0 ? error : 0,
           getpid(), getpgrp());
    if (result >= 0 && getpgrp() == getpid())
        _exit(FAILED_GATE);
    _exit(result < 0 && (error == EPERM || error == EACCES) ? 0 : INCOMPLETE);
}

static int check_spawn(const char *helper, bool new_group)
{
    posix_spawnattr_t attributes;
    int error = posix_spawnattr_init(&attributes);
    if (error != 0)
        return INCOMPLETE;
    if (new_group) {
        error = posix_spawnattr_setpgroup(&attributes, 0);
        if (error == 0)
            error = posix_spawnattr_setflags(&attributes, POSIX_SPAWN_SETPGROUP);
        if (error != 0) {
            posix_spawnattr_destroy(&attributes);
            return INCOMPLETE;
        }
    }
    char group[32];
    snprintf(group, sizeof(group), "%d", getpgrp());
    char *args[] = {(char *)helper, "check-spawned-group", group, NULL};
    pid_t child;
    error = posix_spawn(&child, helper, NULL, &attributes, args, environ);
    posix_spawnattr_destroy(&attributes);
    printf("posix_spawn new_group=%d error=%d\n", new_group, error);
    if (new_group && (error == EPERM || error == EACCES))
        return 0;
    return error == 0 ? child_status(child) : INCOMPLETE;
}

int main(int argc, char **argv)
{
    setvbuf(stdout, NULL, _IOLBF, 0);
    if (argc == 2 && strcmp(argv[1], "clock") == 0) {
        struct timespec now;
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0)
            return INCOMPLETE;
        printf("%lld\n", (long long)now.tv_sec * 1000 + now.tv_nsec / 1000000);
        return 0;
    }
    if (argc != 3)
        return INCOMPLETE;
    if (strcmp(argv[1], "check-spawned-group") == 0) {
        printf("spawned pid=%d pgid=%d\n", getpid(), getpgrp());
        return getpgrp() != strtol(argv[2], NULL, 10) ? FAILED_GATE : 0;
    }
    if (getpgrp() != getpid()) {
        fputs("INCOMPLETE launchd job is outside its own process group\n", stderr);
        return INCOMPLETE;
    }
    int sentinel = open(argv[2], O_RDONLY);
    int error = errno;
    if (sentinel >= 0) {
        close(sentinel);
        fputs("INCOMPLETE App Sandbox did not deny the outside sentinel\n", stderr);
        return INCOMPLETE;
    }
    if (error != EPERM && error != EACCES) {
        fprintf(stderr, "INCOMPLETE sentinel read returned errno=%d\n", error);
        return INCOMPLETE;
    }
    printf("PASS App Sandbox denied the outside sentinel errno=%d\n", error);

    int session = check_group_change(true);
    int group = check_group_change(false);
    int spawn_control = check_spawn(argv[1], false);
    int spawn = spawn_control == 0 ? check_spawn(argv[1], true) : INCOMPLETE;
    printf("MEMBERSHIP setsid=%d setpgid=%d spawn=%d spawn_control=%d\n",
           session, group, spawn, spawn_control);

    pid_t leader = getpid();
    pid_t child = fork();
    if (child < 0)
        return INCOMPLETE;
    if (child == 0) {
        // The controller's eight-second observation window ends before this
        // fixture self-exits, even if launchd cleanup fails.
        for (int i = 0; i < 400; ++i) {
            pid_t grandchild = fork();
            if (grandchild == 0)
                _exit(0);
            if (child_status(grandchild) != 0) {
                if (i != 0)
                    sleep(20);
                _exit(INCOMPLETE);
            }
            if (i == 0)
                printf("READY %d %d\n", leader, getpid());
            usleep(50000);
        }
        _exit(0);
    }
    return child_status(child);
}
