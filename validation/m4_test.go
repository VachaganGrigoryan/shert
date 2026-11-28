package validation

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"
)

type m4Gate struct {
	gate
	docker, dockerConfig, socket string
}

type m4ForegroundEnd int

const (
	m4NaturalExit m4ForegroundEnd = iota
	m4NativeInterrupt
	m4DockerInterrupt
)

func TestM4(t *testing.T) {
	g := m4Gate{gate: newGate(t, "M4")}
	g.check(0, "/bin/freebsd-version", "-kru")
	g.check(0, "uname", "-m")
	g.check(0, "go", "version")
	helper := filepath.Join(filepath.Dir(g.command), "shert-frontend")
	if _, err := os.Lstat(helper); errors.Is(err, os.ErrNotExist) {
		helper = filepath.Join(filepath.Dir(g.command), "shert-dockerfile")
	} else {
		must(t, err)
	}
	g.check(0, "/sbin/sha256", g.command, helper)
	g.shert(0, "version")

	g.docker = os.Getenv("SHERT_M4_DOCKER")
	if g.docker == "" {
		var err error
		g.docker, err = exec.LookPath("docker")
		must(t, err)
	}
	g.dockerConfig = os.Getenv("SHERT_M4_DOCKER_CONFIG")
	if g.dockerConfig == "" {
		g.dockerConfig = t.TempDir()
	}
	for _, version := range []struct {
		args []string
		want string
	}{
		{[]string{"--version"}, "29.7.2"},
		{[]string{"compose", "version", "--short"}, "5.5.0"},
	} {
		out, _ := g.run(0, g.client("", version.args...))
		if !m4PinnedVersion(out, version.want) {
			t.Fatalf("pinned client %s required, got %q", version.want, out)
		}
	}

	t.Run("config-parity", func(t *testing.T) {
		g := g
		g.t = t
		g.configParity()
	})
	if t.Failed() {
		return
	}

	// The M2 host setup is a prerequisite. Leave administrator PF rules intact.
	g.networkSetup()
	filter, _ := g.check(0, "/sbin/pfctl", "-sr")
	if !strings.Contains(filter, `anchor "shert/*"`) {
		t.Fatal("M4 requires the Shert PF filter anchor")
	}
	before := g.hostResources()
	t.Cleanup(func() {
		if after := g.hostResources(); !reflect.DeepEqual(before, after) {
			for key, value := range before {
				if value != after[key] {
					t.Errorf("host resources changed for %s\nbefore:\n%s\nafter:\n%s", key, value, after[key])
				}
			}
		}
	})

	nativeRan := false
	t.Run("native-compose", func(t *testing.T) {
		nativeRan = true
		g := g
		g.t = t
		g.nativeStack(g.buildContext())
	})
	if t.Failed() {
		return
	}

	var daemon *m4Process
	startDocker := func() {
		if daemon != nil {
			return
		}
		if !nativeRan {
			// A focused Docker subtest has no native Compose build to reuse.
			ctx := g.buildContext()
			g.shert(0, "build", "-f", filepath.Join(ctx, "Dockerfile"), "-t", m4Image, ctx)
		}
		// Unix socket paths are short. Avoid a long TMPDIR.
		socketDir, err := os.MkdirTemp("/tmp", "sm4-")
		must(t, err)
		t.Cleanup(func() { must(t, os.RemoveAll(socketDir)) })
		g.socket = filepath.Join(socketDir, "docker.sock")
		daemon = g.serve()
	}
	t.Run("docker-compose", func(t *testing.T) {
		startDocker()
		g := g
		g.t = t
		g.dockerStack()
	})
	t.Run("docker-cli-and-sdk", func(t *testing.T) {
		startDocker()
		g := g
		g.t = t
		g.dockerLifecycle()
		g.sdkLifecycle()
	})
	t.Run("socket-restart", func(t *testing.T) {
		startDocker()
		g := g
		g.t = t
		g.socketRestart(daemon)
	})

	networks := g.shertJSON("network", "ls")
	if len(networks) != 1 || networks[0]["name"] != "bridge" {
		t.Errorf("unremoved networks: %v", networks)
	}
	if volumes := g.shertJSON("volume", "ls"); len(volumes) != 0 {
		t.Errorf("unremoved volumes: %v", volumes)
	}
}

func m4PinnedVersion(output, want string) bool {
	_, tail, ok := strings.Cut(output, want)
	return ok && (tail == "" || strings.ContainsRune("_,+ -\r\n", rune(tail[0])))
}

func (g m4Gate) hostResources() map[string]string {
	g.t.Helper()
	result := map[string]string{}
	for _, cmd := range [][]string{
		{"/usr/sbin/jls", "-d", "name"},
		{"/sbin/mount", "-p"},
		{"/sbin/ifconfig", "-l"},
		{"/sbin/pfctl", "-sn"},
		{"/sbin/pfctl", "-sr"},
		{"/sbin/pfctl", "-a", "*", "-sn"},
		{"/sbin/pfctl", "-a", "*", "-sr"},
	} {
		out, _ := g.check(0, cmd[0], cmd[1:]...)
		if cmd[0] == "/sbin/ifconfig" {
			names := strings.Fields(out)
			slices.Sort(names)
			out = strings.Join(names, " ")
		}
		result[strings.Join(cmd, " ")] = out
	}
	command := exec.Command("/usr/bin/pgrep", "-lf", "local-unbound")
	out, err := command.Output()
	var exit *exec.ExitError
	if err != nil && (!errors.As(err, &exit) || exit.ExitCode() != 1) {
		g.t.Fatal(err)
	}
	g.logf("%q exit=%d %s", command.Args, command.ProcessState.ExitCode(), out)
	result["local-unbound"] = string(out)
	leasePaths, err := filepath.Glob("/var/db/shert-networks/lease-*")
	must(g.t, err)
	result["leases"] = strings.Join(leasePaths, "\n")
	return result
}

func (g m4Gate) shertJSON(args ...string) []map[string]any {
	g.t.Helper()
	out, _ := g.shert(0, args...)
	var items []map[string]any
	must(g.t, json.Unmarshal([]byte(out), &items))
	return items
}

func (g m4Gate) configParity() {
	type configCase struct {
		name  string
		files map[string]string
		dir   string
		args  []string
	}
	const minimal = "services:\n  web:\n    image: shert-m4-fixture:1\n"
	var cases []configCase
	for _, name := range []string{"compose.yaml", "compose.yml", "docker-compose.yaml", "docker-compose.yml"} {
		cases = append(cases, configCase{name: name, files: map[string]string{name: minimal}})
	}
	cases = append(cases,
		configCase{name: "parent-discovery", dir: "sub", files: map[string]string{"compose.yaml": minimal}},
		configCase{name: "name-precedence", files: map[string]string{
			"compose.yaml": minimal, "compose.yml": strings.ReplaceAll(minimal, ":1", ":2"),
			"docker-compose.yaml": strings.ReplaceAll(minimal, ":1", ":3"),
		}},
		configCase{name: "explicit-and-merge", args: []string{"-f", "base.yaml", "-f", "addition.yaml", "-p", "cli-name"}, files: map[string]string{
			"compose.yaml": minimal, "base.yaml": "name: file-name\n" + minimal,
			"addition.yaml": "services:\n  web:\n    command: [echo, from-override]\n",
		}},
		configCase{name: "implicit-override", files: map[string]string{
			"compose.yaml": minimal, "compose.override.yaml": "services:\n  web:\n    working_dir: /srv\n",
		}},
		configCase{name: "env-and-tristate", args: []string{"--env-file", "vars.env"}, files: map[string]string{
			"vars.env":    "SHERT_M4_CONFIG_VALUE=override\n",
			"service.env": "SHERT_M4_SERVICE_VALUE=service\n",
			"compose.yaml": `name: rendered
services:
  web:
    image: shert-m4-fixture:${SHERT_M4_CONFIG_VALUE:-unset}
    env_file: service.env
    environment:
      SHERT_M4_UNKNOWN_96531:
      EMPTY: ""
    entrypoint: []
    command: [echo, $$ITEM]
  next:
    image: shert-m4-fixture:1
    command: []
    entrypoint: null
`,
		}},
		configCase{name: "dotenv", files: map[string]string{
			".env":         "SHERT_M4_CONFIG_VALUE=loaded\n",
			"compose.yaml": "services:\n  web:\n    image: shert-m4-fixture:${SHERT_M4_CONFIG_VALUE:?missing fixture value}\n",
		}},
	)
	for _, test := range cases {
		g.t.Run(test.name, func(t *testing.T) {
			g := g
			g.t = t
			root := t.TempDir()
			for file, value := range test.files {
				write(t, root, file, value)
			}
			dir := filepath.Join(root, test.dir)
			must(t, os.MkdirAll(dir, 0755))
			args := append([]string{"compose"}, test.args...)
			args = append(args, "config", "--format", "json")
			native, _ := g.run(0, g.native(dir, args...))
			docker, _ := g.run(0, g.client(dir, args...))
			var gotModel, wantModel any
			// Both clients see precisely the same fixture directory.
			must(t, json.Unmarshal([]byte(native), &gotModel))
			must(t, json.Unmarshal([]byte(docker), &wantModel))
			if !reflect.DeepEqual(gotModel, wantModel) {
				t.Fatalf("normalized config differs\nshert:\n%s\ndocker:\n%s", native, docker)
			}
		})
	}
}

func (g m4Gate) nativeStack(ctx string) {
	const project = "m4-native"
	port := freeTCPPort(g.t)
	dir := g.t.TempDir()
	putStack := func(variant string) { write(g.t, dir, "compose.yaml", m4Stack(ctx, port, variant)) }
	putStack("a")
	compose := g.compose(dir, project, false)
	g.t.Cleanup(func() { g.run(0, compose("down", "-v")) })

	g.run(0, compose("up", "-d", "--build"))
	g.requireHTTP(port, "/", "web>backend:a:0")
	g.requireHTTP(port, "/visit", "web>backend:a:1")
	first := g.projectIDs(project)
	g.run(0, compose("up", "-d"))
	if after := g.projectIDs(project); first != after {
		g.t.Fatalf("unchanged up replaced containers: %v -> %v", first, after)
	}
	putStack("b")
	g.run(0, compose("up", "-d"))
	second := g.projectIDs(project)
	if first[0] == second[0] || first[1] != second[1] {
		g.t.Fatalf("changed up must replace just the backend: %v -> %v", first, second)
	}
	g.requireHTTP(port, "/", "web>backend:b:1")
	g.liveLogs(compose, port, "b", 2)
	g.run(0, compose("down"))
	g.requireClosedPort(port)
	g.run(0, compose("up", "-d"))
	g.requireHTTP(port, "/", "web>backend:b:2")
	g.run(0, compose("down", "-v"))

	g.foreground(compose, port, "b", m4NaturalExit)
	g.run(0, compose("down"))
	g.foreground(compose, port, "b", m4NativeInterrupt)
	g.run(0, compose("down", "-v"))

	interrupted := g.startCommand(compose("up"))
	interrupted.until("backend-startup-out", "web-startup-out")
	ids := g.projectIDs(project)
	interrupted.signal(syscall.SIGKILL)
	interrupted.wait(-1)
	g.run(0, compose("up", "-d"))
	if after := g.projectIDs(project); ids != after {
		g.t.Fatalf("retry after interrupted up replaced live containers: %v -> %v", ids, after)
	}
	g.requireHTTP(port, "/", "web>backend:b:0")
	g.run(0, compose("down", "-v"))

	// A matching name alone never proves native Compose ownership.
	g.shert(0, "volume", "create", project+"_data")
	defer g.shert(0, "volume", "rm", project+"_data")
	_, stderr := g.run(failure, compose("up", "-d"))
	if !strings.Contains(stderr, project+"_data") {
		g.t.Fatalf("collision diagnostic did not identify volume: %s", stderr)
	}
	g.run(0, compose("down", "-v"))
	g.shert(0, "volume", "inspect", project+"_data")
}

func (g m4Gate) dockerStack() {
	const project = "m4-docker"
	port := freeTCPPort(g.t)
	dir := g.t.TempDir()
	write(g.t, dir, "compose.yaml", m4Stack("", port, "stock"))
	compose := g.compose(dir, project, true)
	g.t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	g.run(0, compose("up", "-d", "--no-build", "--pull", "never"))
	g.requireHTTP(port, "/", "web>backend:stock:0")
	g.requireHTTP(port, "/visit", "web>backend:stock:1")
	first := g.projectIDs(project)
	g.run(0, compose("up", "-d", "--no-build", "--pull", "never"))
	if after := g.projectIDs(project); first != after {
		g.t.Fatalf("unchanged Docker Compose up replaced containers: %v -> %v", first, after)
	}
	g.liveLogs(compose, port, "stock", 2)
	g.run(0, compose("down"))
	g.requireClosedPort(port)
	g.run(0, compose("up", "-d", "--no-build", "--pull", "never"))
	g.requireHTTP(port, "/", "web>backend:stock:2")
	g.run(0, compose("down", "-v"))

	g.foreground(compose, port, "stock", m4NaturalExit, "--no-build", "--pull", "never", "--menu=false")
	g.run(0, compose("down"))
	g.foreground(compose, port, "stock", m4DockerInterrupt, "--no-build", "--pull", "never", "--menu=false")
	out, stderr := g.run(0, compose("logs"))
	for _, role := range []string{"backend", "web"} {
		if !strings.Contains(out+stderr, role+"-stop") {
			g.t.Errorf("snapshot missing final %s stdout: %s%s", role, out, stderr)
		}
		stateJSON, _ := g.shert(0, "inspect", project+"-"+role+"-1")
		var state struct {
			Status   string `json:"state"`
			ExitCode *int   `json:"exit_code"`
		}
		must(g.t, json.Unmarshal([]byte(stateJSON), &state))
		if state.Status != "exited" || state.ExitCode == nil || *state.ExitCode != 0 {
			g.t.Errorf("%s did not exit cleanly after SIGINT: %s", role, stateJSON)
		}
	}
	g.run(0, compose("down", "-v"))
}

func (g m4Gate) liveLogs(compose func(...string) *exec.Cmd, port int, variant string, count int) {
	g.t.Helper()
	out, stderr := g.run(0, compose("logs"))
	if !m4Needle(out+stderr, "backend-startup-out", "backend-startup-err", "web-startup-out", "web-startup-err") {
		g.t.Fatalf("snapshot logs omitted a startup stream:\n%s%s", out, stderr)
	}
	follower := g.startCommand(compose("logs", "-f"))
	follower.until("backend-startup-out", "web-startup-out")
	expected := fmt.Sprintf("web>backend:%s:%d", variant, count)
	g.requireHTTP(port, "/visit", expected)
	follower.until("backend-visit-err", "web-visit-err")
	follower.interrupt()
	follower.wait(0, 130, -1)
	g.requireHTTP(port, "/", expected)
}

func (g m4Gate) foreground(compose func(...string) *exec.Cmd, port int, variant string, end m4ForegroundEnd, options ...string) {
	g.t.Helper()
	process := g.startCommand(compose(append([]string{"up"}, options...)...))
	process.until("backend-startup-out", "backend-startup-err", "web-startup-out", "web-startup-err")
	g.requireHTTP(port, "/", "web>backend:"+variant+":0")
	switch end {
	case m4NativeInterrupt:
		process.interrupt()
		process.wait(0)
		// A TERM-aware fixture reports its normal exit through the shared runtime.
		for _, role := range []string{"backend", "web"} {
			if !strings.Contains(process.output(), role+"-stop") {
				g.t.Errorf("foreground output missing final %s stdout: %s", role, process.output())
			}
		}
	case m4DockerInterrupt:
		// The Docker CLI wrapper can report its own SIGINT while the plugin
		// completes graceful stop. The caller verifies both persisted exits.
		process.interrupt()
		process.wait(0, 130)
	case m4NaturalExit:
		g.requireHTTP(port, "/shutdown", "web>backend:"+variant+":0")
		process.wait(0)
	}
	g.requireClosedPort(port)
}

func (g m4Gate) projectIDs(project string) [2]string {
	g.t.Helper()
	var ids [2]string
	for i, service := range []string{"backend", "web"} {
		out, _ := g.shert(0, "inspect", project+"-"+service+"-1")
		var record struct {
			ID string `json:"id"`
		}
		must(g.t, json.Unmarshal([]byte(out), &record))
		if record.ID == "" {
			g.t.Fatalf("missing ID for %s", service)
		}
		ids[i] = record.ID
	}
	return ids
}

func (g m4Gate) compose(dir, project string, docker bool) func(...string) *exec.Cmd {
	return func(args ...string) *exec.Cmd {
		if docker {
			return g.client(dir, append([]string{"compose", "--ansi", "never", "-p", project}, args...)...)
		}
		return g.native(dir, append([]string{"compose", "-p", project}, args...)...)
	}
}

func (g m4Gate) requireHTTP(port int, path, expected string) {
	g.t.Helper()
	client := &http.Client{Timeout: 3 * time.Second, Transport: &http.Transport{DisableKeepAlives: true}}
	address := fmt.Sprintf("http://127.0.0.1:%d%s", port, path)
	var last string
	for deadline := time.Now().Add(45 * time.Second); time.Now().Before(deadline); time.Sleep(150 * time.Millisecond) {
		response, err := client.Get(address)
		if err != nil {
			last = err.Error()
			continue
		}
		body, readErr := io.ReadAll(io.LimitReader(response.Body, 4096))
		response.Body.Close()
		must(g.t, readErr)
		last = fmt.Sprintf("HTTP %d %q", response.StatusCode, body)
		if response.StatusCode == http.StatusOK {
			if string(body) != expected {
				g.t.Fatalf("GET %s -> %s, want %q", address, last, expected)
			}
			g.logf("GET %s -> %s", address, last)
			return
		}
	}
	g.t.Fatalf("GET %s did not become ready: %s", address, last)
}

func (g m4Gate) requireClosedPort(port int) {
	g.t.Helper()
	address := fmt.Sprintf("127.0.0.1:%d", port)
	conn, err := net.DialTimeout("tcp", address, time.Second)
	if err == nil {
		conn.Close()
		g.t.Fatalf("published port %s remained open", address)
	}
	g.logf("port released %s: %v", address, err)
}

func (g m4Gate) native(dir string, args ...string) *exec.Cmd {
	cmd := exec.Command(g.command, append([]string{"--root", g.store}, args...)...)
	cmd.Dir = dir
	cmd.Env = m4Environment()
	return cmd
}

func (g m4Gate) client(dir string, args ...string) *exec.Cmd {
	cmd := exec.Command(g.docker, append([]string{"--config", g.dockerConfig}, args...)...)
	cmd.Dir = dir
	cmd.Env = m4Environment()
	if g.socket != "" {
		cmd.Env = append(cmd.Env, "DOCKER_HOST=unix://"+g.socket)
	}
	return cmd
}

func m4Environment() []string {
	var env []string
	for _, entry := range os.Environ() {
		key, _, _ := strings.Cut(entry, "=")
		if !strings.HasPrefix(key, "DOCKER_") && !strings.HasPrefix(key, "COMPOSE_") &&
			!strings.HasPrefix(key, "SHERT_M4_CONFIG_") && key != "SHERT_M4_UNKNOWN_96531" {
			env = append(env, entry)
		}
	}
	return append(env, "COMPOSE_MENU=false")
}

func (g m4Gate) run(want int, cmd *exec.Cmd) (string, string) {
	g.t.Helper()
	process := g.startCommand(cmd)
	if want == failure {
		process.waitNonzero()
	} else {
		process.wait(want)
	}
	return process.stdout.text(), process.stderr.text()
}

type m4Buffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *m4Buffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *m4Buffer) text() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

type m4Process struct {
	g              m4Gate
	cmd            *exec.Cmd
	stdout, stderr m4Buffer
	done           chan struct{}
	err            error
	reported       bool
}

func (g m4Gate) startCommand(cmd *exec.Cmd) *m4Process {
	g.t.Helper()
	process := &m4Process{g: g, cmd: cmd, done: make(chan struct{})}
	cmd.Stdout, cmd.Stderr = &process.stdout, &process.stderr
	cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
	cmd.WaitDelay = 3 * time.Second
	must(g.t, cmd.Start())
	go func() {
		process.err = cmd.Wait()
		close(process.done)
	}()
	g.t.Cleanup(func() {
		select {
		case <-process.done:
		default:
			_ = syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL)
			<-process.done
		}
		process.report()
	})
	return process
}

func (p *m4Process) output() string {
	return p.stdout.text() + p.stderr.text()
}

func (p *m4Process) until(markers ...string) {
	p.g.t.Helper()
	for deadline := time.Now().Add(2 * time.Minute); time.Now().Before(deadline); time.Sleep(75 * time.Millisecond) {
		if m4Needle(p.output(), markers...) {
			return
		}
		select {
		case <-p.done:
			p.report()
			p.g.t.Fatalf("%q exited before output %q appeared:\n%s", p.cmd.Args, markers, p.output())
		default:
		}
	}
	p.g.t.Fatalf("%q timed out waiting for %q:\n%s", p.cmd.Args, markers, p.output())
}

func (p *m4Process) interrupt() {
	p.signal(syscall.SIGINT)
}

func (p *m4Process) signal(signal syscall.Signal) {
	p.g.t.Helper()
	must(p.g.t, syscall.Kill(-p.cmd.Process.Pid, signal))
}

func (p *m4Process) await() int {
	p.g.t.Helper()
	select {
	case <-p.done:
		p.report()
	case <-time.After(8 * time.Minute):
		p.g.t.Fatalf("%q did not exit:\n%s", p.cmd.Args, p.output())
	}
	return p.cmd.ProcessState.ExitCode()
}

func (p *m4Process) wait(allowed ...int) {
	p.g.t.Helper()
	if code := p.await(); !slices.Contains(allowed, code) {
		p.g.t.Fatalf("%q exit=%d, want one of %v: %v\n%s", p.cmd.Args, code, allowed, p.err, p.output())
	}
}

func (p *m4Process) waitNonzero() {
	p.g.t.Helper()
	if code := p.await(); code == 0 {
		p.g.t.Fatalf("%q succeeded unexpectedly:\n%s", p.cmd.Args, p.output())
	}
}

func (p *m4Process) report() {
	if !p.reported {
		p.reported = true
		fmt.Fprintf(p.g.evidence, "%q\ndir=%q\nexit=%d\n%s\n", p.cmd.Args, p.cmd.Dir,
			p.cmd.ProcessState.ExitCode(), p.output())
	}
}

func (g m4Gate) serve() *m4Process {
	g.t.Helper()
	daemon := g.startCommand(g.native("", "serve", "--socket", g.socket))
	for deadline := time.Now().Add(45 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		ctx, cancel := context.WithTimeout(context.Background(), time.Second)
		conn, err := (&net.Dialer{}).DialContext(ctx, "unix", g.socket)
		cancel()
		if err == nil {
			conn.Close()
			info, err := os.Lstat(g.socket)
			must(g.t, err)
			if info.Mode()&os.ModeSocket == 0 || info.Mode().Perm() != 0600 {
				g.t.Fatalf("socket mode is %v, want socket 0600", info.Mode())
			}
			return daemon
		}
		select {
		case <-daemon.done:
			g.t.Fatalf("socket server exited during startup:\n%s", daemon.output())
		default:
		}
	}
	g.t.Fatalf("socket never became available:\n%s", daemon.output())
	return nil
}

func (g m4Gate) dockerLifecycle() {
	const name = "m4-cli-idle"
	g.run(0, g.client("", "version"))
	cleanup := true
	g.t.Cleanup(func() {
		if cleanup {
			_ = g.client("", "rm", "-f", name).Run()
		}
	})
	g.run(0, g.client("", "create", "--pull=never", "--name", name, m4Image, "/fixture", "idle"))
	g.run(0, g.client("", "start", name))
	out, _ := g.run(0, g.client("", "ps", "-a"))
	if !strings.Contains(out, name) {
		g.t.Fatalf("docker ps omitted %s:\n%s", name, out)
	}
	out, _ = g.run(0, g.client("", "inspect", "--format", "{{.State.Running}}", name))
	if out != "true\n" {
		g.t.Fatalf("docker inspect reports %q", out)
	}
	logs, diagnostics := g.run(0, g.client("", "logs", name))
	if !strings.Contains(logs, "idle-startup-out") || !strings.Contains(diagnostics, "idle-startup-err") {
		g.t.Fatalf("docker logs mixed or omitted streams: %q %q", logs, diagnostics)
	}
	out, stderr := g.run(19, g.client("", "exec", name, "/fixture", "exec"))
	if out != "exec-out\n" || stderr != "exec-err\n" {
		g.t.Fatalf("docker exec mixed or lost streams: %q %q", out, stderr)
	}
	g.run(0, g.client("", "stop", name))
	out, _ = g.run(0, g.client("", "wait", name))
	if out != "0\n" {
		g.t.Fatalf("graceful stop status is %q", out)
	}
	g.run(0, g.client("", "rm", name))
	cleanup = false
}

func (g m4Gate) socketRestart(daemon *m4Process) {
	const name = "m4-cli-restart"
	g.run(0, g.client("", "create", "--pull=never", "--name", name, m4Image, "/fixture", "idle"))
	g.t.Cleanup(func() {
		g.shert(0, "stop", name)
		g.shert(0, "rm", name)
	})
	g.run(0, g.client("", "start", name))
	daemon.interrupt()
	daemon.wait(0, -1)
	g.serve()
	out, _ := g.run(0, g.client("", "inspect", "--format", "{{.State.Running}}", name))
	if out != "true\n" {
		g.t.Fatalf("socket restart changed the jail state to %q", out)
	}
}
