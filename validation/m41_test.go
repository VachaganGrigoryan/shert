package validation

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestM41(t *testing.T) {
	g := m4Gate{gate: newGate(t, "M41")}
	g.m41Installed()
	rcvar, _ := g.check(0, "/usr/sbin/service", "shert_projects", "rcvar")
	if !strings.Contains(rcvar, `shert_projects_enable="NO"`) {
		t.Fatalf("expected the boot service disabled before configuring projects: %s", rcvar)
	}
	baseline := g.hostResources()
	t.Cleanup(func() { g.m41CompareHost(baseline, false) })

	t.Run("doctor", func(t *testing.T) {
		g := g
		g.t = t
		g.m41Doctor()
	})
	t.Run("saved-project", func(t *testing.T) {
		g := g
		g.t = t
		g.m41Projects()
	})
}

func (g m4Gate) m41Installed() {
	g.t.Helper()
	if g.command != "/usr/local/bin/shert" {
		g.t.Fatal("set SHERT_BIN=/usr/local/bin/shert to test the installed package")
	}
	g.check(0, "/usr/local/sbin/pkg", "info", "shert")
	g.check(0, "/bin/freebsd-version", "-kru")
	g.check(0, "/sbin/sha256", g.command, "/usr/local/bin/shert-frontend")
	g.shert(0, "version")
}

func (g m4Gate) m41Doctor() {
	t := g.t
	parent := t.TempDir()
	absent := filepath.Join(parent, "absent")
	unsafe := filepath.Join(parent, "unsafe")
	must(t, os.Mkdir(unsafe, 0777))
	must(t, os.Chmod(unsafe, 0777))
	g.m41DoctorLine(0, g.command, g.store, "PASS store:")
	g.m41DoctorLine(0, g.command, absent, "PASS store:", "--network", "bridge")
	g.m41DoctorLine(125, g.command, unsafe, "FAIL store:")
	if _, err := os.Lstat(absent); !os.IsNotExist(err) {
		t.Fatalf("doctor changed an absent store: %v", err)
	}
	entries, err := os.ReadDir(g.store)
	must(t, err)
	if len(entries) != 0 {
		t.Fatalf("doctor wrote to the fresh store: %v", entries)
	}
	entries, err = os.ReadDir(unsafe)
	must(t, err)
	if len(entries) != 0 {
		t.Fatalf("doctor wrote to the unsafe store: %v", entries)
	}

	dir := t.TempDir()
	engine := filepath.Join(dir, "shert")
	m41Copy(t, g.command, engine)
	g.m41DoctorLine(125, engine, g.store, "FAIL frontend:")
	legacy := filepath.Join(dir, "shert-dockerfile")
	m41Copy(t, filepath.Join(filepath.Dir(g.m41OldBinary()), "shert-dockerfile"), legacy)
	g.m41DoctorLine(125, engine, g.store, "incompatible Dockerfile helper protocol")
	must(t, os.Remove(legacy))
	m41Copy(t, "/usr/local/bin/shert-frontend", legacy)
	g.m41DoctorLine(0, engine, g.store, "PASS frontend:")
	write(t, dir, "compose.yaml", m4Stack("", 18080, "legacy"))
	g.check(0, engine, "compose", "-f", filepath.Join(dir, "compose.yaml"), "config", "--format", "json")
	preferred := filepath.Join(dir, "shert-frontend")
	must(t, os.WriteFile(preferred, []byte("#!/bin/sh\nprintf '%s\\n' '{\"version\":99}'\n"), 0755))
	g.m41DoctorLine(125, engine, g.store, "FAIL frontend:")

	// The guest is disposable. Restore the configured live values even on a
	// failed assertion, before comparing the host inventory.
	t.Run("forwarding-disabled", func(t *testing.T) {
		g := g
		g.t = t
		g.check(0, "/sbin/sysctl", "net.inet.ip.forwarding=0")
		t.Cleanup(func() { g.check(0, "/sbin/sysctl", "net.inet.ip.forwarding=1") })
		g.m41DoctorLine(125, g.command, g.store, "FAIL IPv4 forwarding:", "--network", "bridge")
		out, _ := g.check(0, "/sbin/sysctl", "-n", "net.inet.ip.forwarding")
		if strings.TrimSpace(out) != "0" {
			t.Fatalf("doctor changed forwarding: %s", out)
		}
	})
	t.Run("pf-disabled", func(t *testing.T) {
		g := g
		g.t = t
		g.check(0, "/sbin/pfctl", "-d")
		t.Cleanup(func() { g.check(0, "/sbin/pfctl", "-e") })
		g.m41DoctorLine(125, g.command, g.store, "FAIL PF:", "--network", "bridge")
		out, _ := g.check(0, "/sbin/pfctl", "-s", "info")
		if !strings.Contains(out, "Status: Disabled") {
			t.Fatalf("doctor changed PF state: %s", out)
		}
	})
	g.m41DoctorLine(0, g.command, g.store, "PASS PF filter anchor:", "--network", "bridge")
}

func m41Copy(t *testing.T, source, target string) {
	t.Helper()
	in, err := os.Open(source)
	must(t, err)
	defer in.Close()
	out, err := os.OpenFile(target, os.O_CREATE|os.O_EXCL|os.O_WRONLY, 0755)
	must(t, err)
	_, err = io.Copy(out, in)
	closeErr := out.Close()
	must(t, err)
	must(t, closeErr)
}

func (g m4Gate) m41DoctorLine(code int, engine, root, line string, options ...string) {
	g.t.Helper()
	out, stderr := g.check(code, engine, append([]string{"--root", root, "doctor"}, options...)...)
	if !strings.Contains(out+stderr, line) {
		g.t.Fatalf("doctor omitted %q: %s%s", line, out, stderr)
	}
}

func (g m4Gate) m41OldBinary() string {
	g.t.Helper()
	binary := os.Getenv("SHERT_M41_M4_BIN")
	if !filepath.IsAbs(binary) || binary == g.command {
		g.t.Fatal("set SHERT_M41_M4_BIN to the absolute path of the archived M4 engine")
	}
	return binary
}

func (g m4Gate) m41Projects() {
	t := g.t
	const project = "m41-release"
	unrelated := t.TempDir()
	stack := t.TempDir()
	config := filepath.Join(stack, "compose.yaml")
	port := freeTCPPort(t)
	context := g.buildContext()
	must(t, os.Remove(filepath.Join(context, "Shertfile")))
	must(t, os.Rename(filepath.Join(context, "Dockerfile"), filepath.Join(context, "Shertfile")))
	g.run(0, g.native(unrelated, "build", "-t", m4Image, context))
	write(t, stack, "compose.yaml", m4Stack("", port, "upgrade"))
	g.run(0, g.compose(stack, project, false)("config", "--format", "json"))
	old := g
	old.command = g.m41OldBinary()
	t.Cleanup(func() { g.shert(0, "compose", "-p", project, "down", "-v") })
	old.run(0, old.compose(stack, project, false)("up", "-d"))
	g.requireHTTP(port, "/visit", "web>backend:upgrade:1")
	ids := g.projectIDs(project)
	must(t, os.Remove(config))

	compose := g.compose(unrelated, project, false)
	cursor := len(g.m41Events())
	g.run(0, compose("stop"))
	g.run(0, compose("stop"))
	g.m41RequireEvents(cursor, []m41Event{{Action: "stop", ID: ids[1]}, {Action: "stop", ID: ids[0]}})
	g.m41Exited(ids)
	g.requireClosedPort(port)

	// Hold the web service port so startup fails after the backend starts.
	listener, err := net.Listen("tcp4", fmt.Sprintf("127.0.0.1:%d", port))
	must(t, err)
	t.Cleanup(func() { _ = listener.Close() })
	cursor = len(g.m41Events())
	g.run(125, compose("start"))
	g.m41RequireEvents(cursor, []m41Event{{Action: "start", ID: ids[0]}, {Action: "stop", ID: ids[0]}})
	g.m41Exited([2]string{ids[0], ""})

	// An already running service is outside the rollback set.
	g.shert(0, "start", ids[0])
	g.run(125, compose("start"))
	g.m41RequireState(ids[0], "running")
	g.run(0, compose("stop"))
	must(t, listener.Close())

	cursor = len(g.m41Events())
	g.run(0, compose("start"))
	g.run(0, compose("start"))
	g.m41RequireEvents(cursor, []m41Event{{Action: "start", ID: ids[0]}, {Action: "start", ID: ids[1]}})
	if got := g.projectIDs(project); got != ids {
		t.Fatalf("restart replaced containers: %v -> %v", ids, got)
	}
	g.requireHTTP(port, "/", "web>backend:upgrade:1")

	g.run(0, compose("stop"))
	g.shert(0, "rm", ids[1])
	cursor = len(g.m41Events())
	g.run(125, compose("start"))
	g.m41RequireEvents(cursor, nil)
	g.m41Exited([2]string{ids[0], ""})
	g.run(125, g.compose(unrelated, "m41-unknown", false)("start"))
	if _, err := os.Lstat(filepath.Join(g.store, "compose", "m41-unknown")); !os.IsNotExist(err) {
		t.Fatalf("start created an unknown project directory: %v", err)
	}
	absent := filepath.Join(unrelated, "absent")
	g.check(125, g.command, "--root", absent, "compose", "-p", project, "start")
	if _, err := os.Lstat(absent); !os.IsNotExist(err) {
		t.Fatalf("start created an absent store: %v", err)
	}
}

type m41Event struct {
	Action string
	ID     string
}

func (g m4Gate) m41Events() []m41Event {
	g.t.Helper()
	data, err := os.ReadFile(filepath.Join(g.store, "events.json"))
	must(g.t, err)
	var events []m41Event
	must(g.t, json.Unmarshal(data, &events))
	return events
}

func (g m4Gate) m41RequireEvents(cursor int, want []m41Event) {
	g.t.Helper()
	events := g.m41Events()
	if cursor > len(events) {
		g.t.Fatalf("lifecycle history shrank from %d to %d events", cursor, len(events))
	}
	var got []m41Event
	for _, event := range events[cursor:] {
		if event.Action == "start" || event.Action == "stop" {
			got = append(got, event)
		}
	}
	if !slices.Equal(got, want) {
		g.t.Fatalf("lifecycle events = %v, want %v", got, want)
	}
	g.logf("lifecycle events: %v", got)
}

// Use a nonalphabetical list to check that rc.d respects configuration order.
var m41Listed = [2]string{"m41-secondary", "m41-listed"}

const m41Unlisted = "m41-unlisted"

type m41BootProject struct {
	Name string
	Port int
	IDs  [2]string
}

type m41BootState struct {
	BootTime string
	Before   map[string]string
	Images   string
	Cursor   int
	Listed   [2]m41BootProject
	Unlisted m41BootProject
}

func TestM41Boot(t *testing.T) {
	phase := os.Getenv("SHERT_M41_BOOT")
	if phase == "" {
		t.Skip("set SHERT_M41_BOOT=prepare before reboot or verify after reboot")
	}
	g := m4Gate{gate: newGate(t, "M41")}
	dir := os.Getenv("SHERT_M41_BOOT_DIR")
	if !filepath.IsAbs(dir) || filepath.Clean(dir) != dir || dir == "/" {
		t.Fatal("set SHERT_M41_BOOT_DIR to a clean absolute path in the guest artifacts directory")
	}
	g.m41Installed()
	g.store = filepath.Join(dir, "store")
	switch phase {
	case "prepare":
		g.m41BootPrepare(dir)
	case "verify":
		g.m41BootVerify(dir)
	default:
		t.Fatal("set SHERT_M41_BOOT=prepare before reboot or verify after reboot")
	}
}

func (g m4Gate) m41BootPrepare(dir string) {
	t := g.t
	must(t, os.Mkdir(dir, 0700))
	bootTime, _ := g.check(0, "/sbin/sysctl", "-n", "kern.boottime")
	state := m41BootState{BootTime: bootTime, Before: g.hostResources()}
	old := g
	old.command = g.m41OldBinary()
	ctx := old.buildContext()
	old.shert(0, "build", "-f", filepath.Join(ctx, "Dockerfile"), "-t", m4Image, ctx)
	prepare := func(project string) m41BootProject {
		stack := t.TempDir()
		port := freeTCPPort(t)
		write(t, stack, "compose.yaml", m4Stack("", port, project))
		old.run(0, old.compose(stack, project, false)("up", "-d"))
		g.requireHTTP(port, "/visit", "web>backend:"+project+":1")
		return m41BootProject{Name: project, Port: port, IDs: g.projectIDs(project)}
	}
	for i, name := range m41Listed {
		state.Listed[i] = prepare(name)
	}
	state.Unlisted = prepare(m41Unlisted)
	g.shert(0, "compose", "-p", m41Unlisted, "stop")
	g.m41Exited(state.Unlisted.IDs)
	// Keep the listed services running to exercise rc.d on system shutdown.
	state.Images, _ = g.shert(0, "images")
	state.Cursor = len(g.m41Events())
	data, err := json.MarshalIndent(state, "", "  ")
	must(t, err)
	must(t, os.WriteFile(filepath.Join(dir, "state.json"), data, 0600))
}

func (g m4Gate) m41BootVerify(dir string) {
	t := g.t
	archive := os.Getenv("SHERT_M41_PACKAGE")
	if !filepath.IsAbs(archive) {
		t.Fatal("set SHERT_M41_PACKAGE to the absolute path of the installed package")
	}
	data, err := os.ReadFile(filepath.Join(dir, "state.json"))
	must(t, err)
	var state m41BootState
	must(t, json.Unmarshal(data, &state))
	bootTime, _ := g.check(0, "/sbin/sysctl", "-n", "kern.boottime")
	if bootTime == state.BootTime {
		t.Fatal("guest has not rebooted since prepare")
	}
	for i, project := range state.Listed {
		if project.Name != m41Listed[i] {
			t.Fatalf("unexpected boot checkpoint project %q, want %q", project.Name, m41Listed[i])
		}
		g.requireHTTP(project.Port, "/", "web>backend:"+project.Name+":1")
	}
	g.requireClosedPort(state.Unlisted.Port)
	g.m41Exited(state.Unlisted.IDs)
	var stopped, started []m41Event
	for _, project := range slices.Backward(state.Listed[:]) {
		stopped = append(stopped, m41Event{Action: "stop", ID: project.IDs[1]}, m41Event{Action: "stop", ID: project.IDs[0]})
	}
	for _, project := range state.Listed {
		started = append(started, m41Event{Action: "start", ID: project.IDs[0]}, m41Event{Action: "start", ID: project.IDs[1]})
	}
	g.m41RequireEvents(state.Cursor, slices.Concat(stopped, started))
	cursor := len(g.m41Events())
	g.check(0, "/usr/sbin/service", "shert_projects", "stop")
	g.m41RequireEvents(cursor, stopped)
	for _, project := range state.Listed {
		g.m41Exited(project.IDs)
		g.requireClosedPort(project.Port)
	}

	g.check(0, "/usr/local/sbin/pkg", "delete", "-y", "shert")
	for _, path := range []string{g.command, "/usr/local/bin/shert-frontend", "/usr/local/etc/rc.d/shert_projects"} {
		if _, err := os.Lstat(path); !os.IsNotExist(err) {
			t.Fatalf("the package did not remove %s: %v", path, err)
		}
	}
	g.check(0, "/usr/local/sbin/pkg", "add", archive)
	g.m41Installed()
	for _, setting := range [][2]string{
		{"shert_projects_enable", "YES"}, {"shert_projects_root", g.store},
		{"shert_projects_list", strings.Join(m41Listed[:], " ")},
	} {
		key, want := setting[0], setting[1]
		out, _ := g.check(0, "/usr/sbin/sysrc", "-n", key)
		if strings.TrimSpace(out) != want {
			t.Fatalf("package replacement changed %s: %q", key, out)
		}
	}
	images, _ := g.shert(0, "images")
	if images != state.Images {
		t.Fatal("reboot or package replacement changed the saved images")
	}
	for _, project := range []m41BootProject{state.Listed[0], state.Listed[1], state.Unlisted} {
		if g.projectIDs(project.Name) != project.IDs {
			t.Fatalf("reboot or package replacement changed the records for %s", project.Name)
		}
		g.shert(0, "compose", "-p", project.Name, "start")
		g.requireHTTP(project.Port, "/", "web>backend:"+project.Name+":1")
		g.shert(0, "compose", "-p", project.Name, "down", "-v")
	}
	g.m41CompareHost(state.Before, true)
}

func (g m4Gate) m41RequireState(id, want string) *int {
	g.t.Helper()
	out, _ := g.shert(0, "inspect", id)
	var state struct {
		State    string `json:"state"`
		ExitCode *int   `json:"exit_code"`
	}
	must(g.t, json.Unmarshal([]byte(out), &state))
	if state.State != want {
		g.t.Fatalf("container %s has state %s, want %s", id, state.State, want)
	}
	return state.ExitCode
}

func (g m4Gate) m41Exited(ids [2]string) {
	g.t.Helper()
	for _, id := range ids {
		if id != "" {
			if code := g.m41RequireState(id, "exited"); code == nil || *code != 0 {
				g.t.Fatalf("container %s did not exit gracefully", id)
			}
		}
	}
}

func (g m4Gate) m41CompareHost(before map[string]string, rebooted bool) {
	g.t.Helper()
	after := g.hostResources()
	if rebooted {
		// The host resolver can receive a new PID across boots.
		for _, sample := range []map[string]string{before, after} {
			var names []string
			for _, line := range strings.Split(sample["local-unbound"], "\n") {
				if _, name, ok := strings.Cut(line, " "); ok {
					names = append(names, name)
				}
			}
			sample["local-unbound"] = strings.Join(names, "\n")
		}
	}
	for key, value := range before {
		if after[key] != value {
			g.t.Errorf("host resources changed for %s\nbefore:\n%s\nafter:\n%s", key, value, after[key])
		}
	}
}
