package validation

import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
)

const m42Image = "shert-m42-fixture:1"

func (g m4Gate) m42Context() string {
	g.t.Helper()
	dir := g.t.TempDir()
	write(g.t, dir, "fixture.go", m42Fixture)
	g.check(0, "/usr/bin/env", "CGO_ENABLED=0", "go", "build", "-trimpath",
		"-o", filepath.Join(dir, "fixture"), filepath.Join(dir, "fixture.go"))
	write(g.t, dir, "etc/fixture", "resolver injection directory\n")
	write(g.t, dir, "work/fixture", "working directory\n")
	write(g.t, dir, "Shertfile", m42ServiceRecipe)
	return dir
}

const m42ServiceRecipe = `FROM scratch
COPY fixture /fixture
COPY etc/ /etc/
COPY work/ /work/
WORKDIR /work
SHELL ["/fixture","shell","m42"]
HEALTHCHECK --interval=200ms --timeout=2s --start-period=15s --start-interval=150ms --retries=2 CMD probe-image
CMD ["/fixture","idle"]
`

func m42Stack(dir, probe, extra string) string {
	build := ""
	if dir != "" {
		build = fmt.Sprintf("    build: {context: %s}\n", strconv.Quote(dir))
	}
	return fmt.Sprintf(`services:
  backend:
    image: %s
%s    command: ["/fixture", "backend"]
    user: "123:456"
    environment:
      M42_EXPECT_PROBE: %s
%s  web:
    image: %s
    command: ["/fixture", "web"]
    depends_on:
      backend:
        condition: service_healthy
    volumes:
      - data:/data
  debug:
    image: %s
    profiles: [debug]
    volumes:
      - debug-data:/debug
    networks: [debug]
networks:
  debug:
volumes:
  data:
  debug-data:
`, m42Image, build, strconv.Quote(probe), extra, m42Image, m42Image)
}

func m42SymlinkFixture(dir string) error {
	return os.Symlink("/target", filepath.Join(dir, "link"))
}

const m42Fixture = `package main

import (
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func main() {
	args := os.Args[1:]
	role := args[0]
	if role == "shell" {
		if len(args) < 3 || args[1] != "m42" {
			fail("wrong SHELL arguments: %v", args)
		}
		role = args[2]
	}
	switch role {
	case "build-shell":
		must(os.WriteFile("/shell-built", []byte("shell-ran"), 0644))
	case "shell-command":
		fmt.Println("shell-command")
	case "default-shell":
		fmt.Println("default-shell")
	case "identity":
		fmt.Printf("%d:%d %s\n", os.Getuid(), os.Getgid(), strings.Join(args[1:], "|"))
	case "stat":
		for _, path := range args[1:] {
			fi, err := os.Lstat(path)
			must(err)
			stat := fi.Sys().(*syscall.Stat_t)
			fmt.Printf("%s %04o %d:%d\n", path, stat.Mode&07777, stat.Uid, stat.Gid)
		}
	case "exit":
		fmt.Println("stdout:" + strings.Join(args[2:], "|"))
		fmt.Fprintln(os.Stderr, "stderr")
		code, err := strconv.Atoi(args[1])
		must(err)
		os.Exit(code)
	case "read":
		data, err := os.ReadFile(args[1])
		must(err)
		fmt.Print(string(data))
	case "probe-image", "probe-yaml":
		cwd, err := os.Getwd()
		must(err)
		if cwd != "/work" || os.Getuid() != 123 || os.Getgid() != 456 || os.Getenv("M42_EXPECT_PROBE") != role {
			fail("unexpected probe role, cwd or identity: %s %s %d:%d", role, cwd, os.Getuid(), os.Getgid())
		}
		connect("127.0.0.1")
	case "probe-fail":
		fail("m42 intentional health failure")
	case "probe-timeout":
		child := exec.Command("/fixture", "probe-descendant")
		child.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
		must(child.Start())
		file, err := os.OpenFile("/work/probe-pids", os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0644)
		must(err)
		_, err = fmt.Fprintln(file, child.Process.Pid)
		must(err)
		must(file.Close())
		_, _ = io.CopyN(os.Stdout, strings.NewReader(strings.Repeat("x", 1<<16)), 1<<16)
		_ = child.Wait()
	case "probe-descendant":
		signal.Ignore(syscall.SIGTERM)
		wait()
	case "probe-descendants-gone":
		data, err := os.ReadFile("/work/probe-pids")
		must(err)
		for _, value := range strings.Fields(string(data)) {
			pid, err := strconv.Atoi(value)
			must(err)
			if err := syscall.Kill(pid, 0); !errors.Is(err, syscall.ESRCH) {
				fail("probe descendant %d still exists: %v", pid, err)
			}
		}
	case "backend":
		trap()
		time.Sleep(2500 * time.Millisecond)
		listener, err := net.Listen("tcp4", "0.0.0.0:18081")
		must(err)
		defer listener.Close()
		for {
			connection, err := listener.Accept()
			must(err)
			serveReadiness(connection)
		}
	case "web":
		trap()
		status := "ready"
		readiness := dial("backend")
		if readiness != nil {
			status = "too-early"
		}
		file, err := os.OpenFile("/data/order", os.O_CREATE|os.O_APPEND|os.O_WRONLY, 0644)
		must(err)
		_, err = fmt.Fprintln(file, status)
		must(err)
		must(file.Close())
		if status != "ready" {
			fail("web started before backend became reachable: %v", readiness)
		}
		wait()
	case "idle":
		trap()
		wait()
	default:
		fail("unknown role %q", role)
	}
}

func dial(host string) error {
	connection, err := net.DialTimeout("tcp4", host+":18081", 500*time.Millisecond)
	if err != nil {
		return err
	}
	// The probing client closes first. Abort the session after the exchange
	// to avoid TIME_WAIT references during VNET teardown.
	defer connection.Close()
	if err := connection.(*net.TCPConn).SetLinger(0); err != nil {
		return err
	}
	if err := connection.SetDeadline(time.Now().Add(time.Second)); err != nil {
		return err
	}
	if _, err := connection.Write([]byte{1}); err != nil {
		return err
	}
	var answer [1]byte
	if _, err := io.ReadFull(connection, answer[:]); err != nil {
		return err
	}
	if answer[0] != 1 {
		return errors.New("unexpected readiness response")
	}
	return nil
}

func serveReadiness(connection net.Conn) {
	defer connection.Close()
	if err := connection.SetDeadline(time.Now().Add(time.Second)); err != nil {
		return
	}
	var request [1]byte
	if _, err := io.ReadFull(connection, request[:]); err != nil {
		return
	}
	if _, err := connection.Write(request[:]); err != nil {
		return
	}
	_, _ = connection.Read(request[:])
}

func connect(host string) {
	must(dial(host))
}

func trap() {
	signals := make(chan os.Signal, 1)
	signal.Notify(signals, syscall.SIGTERM)
	go func() {
		<-signals
		os.Exit(0)
	}()
}

func wait() {
	for {
		time.Sleep(time.Hour)
	}
}

func must(err error) {
	if err != nil {
		fail("%s", err)
	}
}

func fail(format string, args ...any) {
	fmt.Fprintf(os.Stderr, format+"\n", args...)
	os.Exit(1)
}
`
