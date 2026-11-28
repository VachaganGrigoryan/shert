package validation

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestM42(t *testing.T) {
	g := m4Gate{gate: newGate(t, "M42")}
	g.m41Installed()
	g.m41DoctorLine(0, g.command, g.store, "build protocol v4", "--network", "bridge")
	baseline := g.hostResources()
	t.Cleanup(func() { g.m41CompareHost(baseline, false) })

	ctx := g.m42Context()
	for _, test := range []struct {
		name string
		run  func(m4Gate, string)
	}{
		{"build-metadata", m4Gate.m42BuildMetadata},
		{"recipe-selection", m4Gate.m42RecipeSelection},
		{"native-compose", m4Gate.m42NativeCompose},
		{"failed-health", m4Gate.m42FailedHealth},
		{"probe-timeout", m4Gate.m42ProbeTimeout},
		{"legacy-store-and-helper", m4Gate.m42Legacy},
	} {
		t.Run(test.name, func(t *testing.T) {
			g := g
			g.t = t
			test.run(g, ctx)
		})
	}
}

func (g m4Gate) m42BuildMetadata(ctx string) {
	t := g.t
	dir := t.TempDir()
	m41Copy(t, filepath.Join(ctx, "fixture"), filepath.Join(dir, "fixture"))
	write(t, dir, "local", "payload\n")
	write(t, dir, "nested/data", "tree\n")
	must(t, os.Chmod(filepath.Join(dir, "nested", "data"), 0600))
	write(t, dir, "target", "unchanged symlink target\n")
	must(t, m42SymlinkFixture(dir))
	write(t, dir, "Shertfile", `FROM scratch AS parent
COPY fixture /fixture
COPY target /target
COPY --chmod=u=rwX,go=rX --chown=123:456 nested/ /tree/
COPY --chmod=0755 --chown=123:456 link /link
ARG MODE=0640
COPY --chmod=${MODE} --chown=123 local /local
SHELL ["/fixture","shell","m42"]
RUN build-shell
RUN ["/fixture","read","/shell-built"]
HEALTHCHECK --interval=2s --timeout=1s --start-period=5s --start-interval=100ms --retries=4 CMD probe-image
USER 123:456
EXPOSE 18081 18082/udp
LABEL inherited=yes overridable=parent
ENTRYPOINT ["/fixture","identity","parent"]
CMD ["default"]
FROM parent AS child
LABEL overridable=child
ENTRYPOINT ["/fixture","identity","child"]
FROM parent AS inherited-shell
ENTRYPOINT []
CMD shell-command
FROM parent AS disable-probe
HEALTHCHECK NONE
`)
	build := func(stage, tag string, opts ...string) string {
		args := []string{"build", "--target", stage, "-t", tag}
		out, _ := g.shert(0, append(append(args, opts...), dir)...)
		digest := strings.LastIndex(out, "sha256:")
		if digest < 0 {
			t.Fatalf("build omitted the image digest: %q", out)
		}
		return strings.TrimSpace(out[digest:])
	}
	parent := build("parent", "m42-parent")
	again, stderr := g.shert(0, "build", "--target", "parent", "-t", "m42-parent", dir)
	if strings.TrimSpace(again) != parent || !strings.Contains(stderr, "cached stage") {
		t.Fatalf("repeated COPY did not reuse the expected stage: %s%s", again, stderr)
	}
	if changed := build("parent", "m42-mode", "--build-arg", "MODE=0600"); changed == parent {
		t.Fatal("changing the expanded COPY mode reused the original image")
	}
	child := build("child", "m42-child")
	disabled := build("disable-probe", "m42-disabled")
	build("inherited-shell", "m42-shell")
	conf := g.m42ImageConfig(child)
	if conf.User != "123:456" || !slices.Equal(conf.Entrypoint, []string{"/fixture", "identity", "child"}) ||
		len(conf.Cmd) != 0 || !reflect.DeepEqual(conf.Labels, map[string]string{"inherited": "yes", "overridable": "child"}) ||
		len(conf.ExposedPorts) != 2 || conf.ExposedPorts["18081/tcp"] == nil || conf.ExposedPorts["18082/udp"] == nil ||
		!slices.Equal(conf.Shell, []string{"/fixture", "shell", "m42"}) || conf.Healthcheck == nil ||
		!slices.Equal(conf.Healthcheck.Test, []string{"CMD-SHELL", "probe-image"}) ||
		conf.Healthcheck.Interval != int64(2*time.Second) || conf.Healthcheck.Timeout != int64(time.Second) ||
		conf.Healthcheck.StartPeriod != int64(5*time.Second) || conf.Healthcheck.StartInterval != int64(100*time.Millisecond) ||
		conf.Healthcheck.Retries != 4 {
		t.Fatalf("incorrect inherited OCI image metadata: %+v health=%+v", conf, conf.Healthcheck)
	}
	if cfg := g.m42ImageConfig(disabled); cfg.Healthcheck == nil || !slices.Equal(cfg.Healthcheck.Test, []string{"NONE"}) {
		t.Fatalf("image failed to explicitly disable inherited healthcheck: %+v", cfg.Healthcheck)
	}
	out, _ := g.shert(0, "run", "--rm", "m42-parent")
	m42Equal(t, out, "123:456 parent|default\n")
	out, _ = g.shert(0, "run", "--rm", "m42-child", "--literal")
	m42Equal(t, out, "123:456 child|--literal\n")
	out, _ = g.shert(0, "run", "--rm", "m42-shell")
	m42Equal(t, out, "shell-command\n")
	out, _ = g.shert(0, "run", "--rm", "--entrypoint", "/fixture", "m42-parent",
		"stat", "/local", "/tree/data", "/link", "/target")
	for _, fact := range []string{"/local 0640 123:123", "/tree/data 0644 123:456", "123:456\n/target 0644 0:0"} {
		if !strings.Contains(out, fact) {
			t.Fatalf("COPY metadata omitted %q: %q", fact, out)
		}
	}
	out, _ = g.shert(0, "run", "--rm", "--entrypoint", "/fixture", "m42-mode", "stat", "/local")
	m42Equal(t, out, "/local 0600 123:123\n")
}

type m42Config struct {
	User         string
	Env          []string
	Entrypoint   []string
	Cmd          []string
	Shell        []string
	Labels       map[string]string
	ExposedPorts map[string]json.RawMessage
	Healthcheck  *struct {
		Test          []string
		Interval      int64
		Timeout       int64
		StartPeriod   int64
		StartInterval int64
		Retries       int
	}
}

func (g m4Gate) m42ImageConfig(digest string) m42Config {
	g.t.Helper()
	blob := func(digest string) []byte {
		hex, ok := strings.CutPrefix(digest, "sha256:")
		if !ok || len(hex) != 64 {
			g.t.Fatalf("invalid digest %q", digest)
		}
		data, err := os.ReadFile(filepath.Join(g.store, "blobs", "sha256", hex))
		must(g.t, err)
		return data
	}
	var manifest struct{ Config struct{ Digest string } }
	must(g.t, json.Unmarshal(blob(digest), &manifest))
	var image struct{ Config m42Config }
	must(g.t, json.Unmarshal(blob(manifest.Config.Digest), &image))
	return image.Config
}

func (g m4Gate) m42RecipeSelection(ctx string) {
	t := g.t
	dir := t.TempDir()
	const project = "m42-recipe"
	compose := g.compose(dir, project, false)
	t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	m41Copy(t, filepath.Join(ctx, "fixture"), filepath.Join(dir, "fixture"))
	write(t, dir, "etc/fixture", "resolver directory\n")
	recipe := func(name string) string {
		return "FROM scratch\nCOPY fixture /fixture\nCOPY etc/ /etc/\nCOPY marker /marker\n" +
			"ENV RECIPE=" + name + "\nCMD [\"/fixture\",\"idle\"]\n"
	}
	write(t, dir, "marker", "adjacent ignore rules worked\n")
	write(t, dir, ".dockerignore", "marker\n")
	write(t, dir, "Shertfile.dockerignore", "# include marker\n")
	write(t, dir, "Shertfile", recipe("shertfile"))
	config := func(file string) {
		build := "      context: .\n"
		if file != "" {
			build += "      dockerfile: " + strconv.Quote(file) + "\n"
		}
		write(t, dir, "compose.yaml", "services:\n  app:\n    build:\n"+build)
	}
	assertBuilt := func(name string) string {
		g.run(0, compose("up", "--build", "-d"))
		var record struct{ ID, Image string }
		out, _ := g.shert(0, "inspect", project+"-app-1")
		must(t, json.Unmarshal([]byte(out), &record))
		out, _ = g.run(0, compose("exec", "-T", "app", "/fixture", "read", "/marker"))
		m42Equal(t, out, "adjacent ignore rules worked\n")
		config := g.m42ImageConfig(record.Image)
		if !slices.Contains(config.Env, "RECIPE="+name) {
			t.Fatalf("wrong recipe built for %q: %+v", name, config)
		}
		return record.ID
	}
	config("Dockerfile")
	g.run(125, compose("up", "--build", "-d"))
	config("")
	lone := assertBuilt("shertfile")
	write(t, dir, "Dockerfile", recipe("dockerfile"))
	write(t, dir, "Dockerfile.dockerignore", "# include marker\n")
	if id := assertBuilt("dockerfile"); id == lone {
		t.Fatal("changed recipe did not recreate the service")
	}
	write(t, dir, "explicit.build", recipe("explicit"))
	write(t, dir, "explicit.build.dockerignore", "# include marker\n")
	config("explicit.build")
	assertBuilt("explicit")
}

func (g m4Gate) m42NativeCompose(ctx string) {
	t := g.t
	const project = "m42-native"
	stack := t.TempDir()
	compose := g.compose(stack, project, false)
	t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	write(t, stack, "compose.yaml", m42Stack(ctx, "probe-yaml", `    healthcheck:
      test: ["CMD", "/fixture", "probe-yaml"]
      interval: 100ms
`))
	up := g.startCommand(compose("up", "--build", "-d"))
	g.m42WaitPS(compose, "backend", "starting")
	up.wait(0)
	g.m42WaitPS(compose, "backend", "healthy")
	g.m42WaitPS(compose, "web", "running")
	g.m42Order(compose, 1)
	ps, _ := g.run(0, compose("ps", "-a"))
	if strings.Contains(ps, project+"-debug-1") {
		t.Fatalf("inactive service was prepared: %s", ps)
	}
	volumes, _ := g.shert(0, "volume", "ls")
	networks, _ := g.shert(0, "network", "ls")
	if strings.Contains(volumes, "debug-data") || strings.Contains(networks, project+"_debug") {
		t.Fatalf("inactive profile provisioned private resources:\n%s\n%s", volumes, networks)
	}
	out, stderr := g.run(19, compose("exec", "-T", "--interactive=false", "web", "/fixture", "exit", "19", "--example", "two words"))
	m42Equal(t, out, "stdout:--example|two words\n")
	m42Equal(t, stderr, "stderr\n")
	g.run(127, compose("exec", "-T", "web", "/does-not-exist"))
	g.run(125, compose("exec", "-T", "debug", "/fixture", "idle"))
	out, _ = g.run(0, compose("ps", "backend"))
	if strings.Contains(out, project+"-web-1") {
		t.Fatalf("service filter leaked another container: %s", out)
	}

	// Change only the saved probe. The health-enabled dependency recreates;
	// the running dependent and its persistent data are left in place.
	before := g.projectIDs(project)
	// Use a YAML string which the image's custom SHELL interprets.
	write(t, stack, "compose.yaml", m42Stack(ctx, "probe-yaml", `    healthcheck:
      test: probe-yaml
      interval: 120ms
`))
	g.run(0, compose("up", "-d"))
	g.m42WaitPS(compose, "backend", "healthy")
	after := g.projectIDs(project)
	if before[0] == after[0] || before[1] != after[1] {
		t.Fatalf("unexpected service recreation: %v -> %v", before, after)
	}
	g.m42Order(compose, 1)

	cmd := compose("up", "-d")
	cmd.Env = append(cmd.Env, "COMPOSE_PROFILES=debug")
	g.run(0, cmd)
	g.m42WaitPS(compose, "debug", "running")
	g.run(0, compose("--profile", "debug", "up", "-d"))
	_, stderr = g.run(125, compose("up", "-d"))
	if !strings.Contains(stderr, "compose down") {
		t.Fatalf("profile shrink omitted recovery action: %s", stderr)
	}
	g.run(0, compose("stop"))
	out, _ = g.run(0, compose("ps", "-a", "backend"))
	if !m4Needle(out, project+"-backend-1", "exited") || strings.Contains(out, "healthy") {
		t.Fatalf("stopped service reported stale health: %s", out)
	}
	g.run(125, compose("exec", "-T", "backend", "/fixture", "idle"))
	start := g.startCommand(compose("start"))
	g.m42WaitPS(compose, "backend", "starting")
	start.wait(0)
	g.m42Order(compose, 2)
	g.run(0, compose("down"))
	g.run(0, compose("up", "-d"))
	g.m42Order(compose, 3)
}

func (g m4Gate) m42FailedHealth(ctx string) {
	t := g.t
	dir := t.TempDir()
	const project = "m42-unhealthy"
	compose := g.compose(dir, project, false)
	t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	g.shert(0, "build", "-t", m42Image, ctx)
	write(t, dir, "compose.yaml", m42Stack("", "probe-yaml", `    healthcheck:
      disable: true
`))
	_, stderr := g.run(125, compose("up", "-d"))
	if !m4Needle(stderr, "web", "backend", "health") {
		t.Fatalf("missing probe failure omitted context: %s", stderr)
	}
	out, _ := g.run(0, compose("ps", "-a"))
	if strings.Contains(out, project+"-") {
		t.Fatalf("invalid health configuration prepared a service: %s", out)
	}
	write(t, dir, "compose.yaml", m42Stack("", "probe-yaml", `    healthcheck:
      test: ["CMD", "/fixture", "probe-fail"]
      interval: 150ms
      timeout: 1s
      start_period: 1ms
      retries: 1
`))
	for _, args := range [][]string{{"up", "-d"}, {"start"}} {
		_, stderr = g.run(125, compose(args...))
		if !m4Needle(stderr, "web", "backend", "unhealthy") {
			t.Fatalf("health failure omitted context: %s", stderr)
		}
		ids := g.projectIDs(project)
		g.m41RequireState(ids[0], "exited")
		g.m41RequireState(ids[1], "created")
	}
	// Keep a running generation outside the rollback set.
	ids := g.projectIDs(project)
	g.shert(0, "start", ids[0])
	g.m42WaitPS(compose, "backend", "unhealthy")
	g.run(125, compose("start"))
	g.m41RequireState(ids[0], "running")
}

func (g m4Gate) m42ProbeTimeout(ctx string) {
	t := g.t
	dir := t.TempDir()
	compose := g.compose(dir, "m42-timeout", false)
	t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	g.shert(0, "build", "-t", m42Image, ctx)
	write(t, dir, "compose.yaml", `services:
  check:
    image: `+m42Image+`
    healthcheck:
      test: ["CMD", "/fixture", "probe-timeout"]
      interval: 4s
      timeout: 600ms
      start_period: 1ms
      retries: 1
`)
	g.run(0, compose("up", "-d"))
	g.m42WaitPS(compose, "check", "unhealthy")
	g.run(0, compose("exec", "-T", "check", "/fixture", "probe-descendants-gone"))
}

func (g m4Gate) m42Legacy(ctx string) {
	t := g.t
	old := g
	old.command = os.Getenv("SHERT_M42_M41_BIN")
	if !filepath.IsAbs(old.command) || old.command == g.command {
		t.Fatal("set SHERT_M42_M41_BIN to the archived M4.1 engine with its sibling frontend")
	}
	helper := filepath.Join(filepath.Dir(old.command), "shert-frontend")
	g.check(0, "/sbin/sha256", old.command, helper)
	dir := t.TempDir()
	const project = "m42-legacy"
	compose := g.compose(dir, project, false)
	t.Cleanup(func() { g.run(0, compose("down", "-v")) })
	write(t, dir, "Dockerfile", "FROM scratch\nCOPY fixture /fixture\nCOPY etc/ /etc/\nCMD [\"/fixture\",\"idle\"]\n")
	m41Copy(t, filepath.Join(ctx, "fixture"), filepath.Join(dir, "fixture"))
	write(t, dir, "etc/fixture", "resolver directory\n")
	write(t, dir, "compose.yaml", "services:\n  old:\n    build: .\nnetworks:\n  spare:\nvolumes:\n  retained:\n")
	old.run(0, old.compose(dir, project, false)("up", "--build", "-d"))
	before, _ := g.shert(0, "inspect", project+"-old-1")
	g.run(0, compose("up", "-d"))
	after, _ := g.shert(0, "inspect", project+"-old-1")
	m42Equal(t, after, before)
	g.run(0, compose("stop"))
	must(t, os.Remove(filepath.Join(dir, "compose.yaml")))
	g.run(0, compose("start"))
	g.m42WaitPS(compose, "old", "running")

	mismatch := t.TempDir()
	engine := filepath.Join(mismatch, "shert")
	m41Copy(t, g.command, engine)
	m41Copy(t, helper, filepath.Join(mismatch, "shert-frontend"))
	g.m41DoctorLine(125, engine, g.store, "FAIL frontend:")
	_, stderr := g.check(125, engine, "--root", g.store, "build", "-t", "m42-mismatch", dir)
	if !strings.Contains(strings.ToLower(stderr), "protocol") {
		t.Fatalf("build protocol mismatch lacked an actionable error: %s", stderr)
	}
	write(t, dir, "compose.yaml", "services:\n  old:\n    build: .\n")
	_, stderr = g.check(125, engine, "--root", g.store, "compose", "-f", filepath.Join(dir, "compose.yaml"), "config")
	if !strings.Contains(strings.ToLower(stderr), "protocol") {
		t.Fatalf("Compose protocol mismatch lacked an actionable error: %s", stderr)
	}
}

func m42Equal(t *testing.T, got, want string) {
	t.Helper()
	if got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func (g m4Gate) m42WaitPS(compose func(...string) *exec.Cmd, service, state string) {
	g.t.Helper()
	deadline := time.Now().Add(30 * time.Second)
	var out string
	for time.Now().Before(deadline) {
		out, _ = g.run(0, compose("ps", "-a"))
		for _, line := range strings.Split(out, "\n") {
			fields := strings.Fields(line)
			if slices.Contains(fields, service) && slices.Contains(fields, state) {
				return
			}
		}
		time.Sleep(75 * time.Millisecond)
	}
	g.t.Fatalf("service %s never reached %s: %s", service, state, out)
}

func (g m4Gate) m42Order(compose func(...string) *exec.Cmd, count int) {
	g.t.Helper()
	want := strings.Repeat("ready\n", count)
	var out string
	for deadline := time.Now().Add(10 * time.Second); time.Now().Before(deadline); time.Sleep(100 * time.Millisecond) {
		probe := g.startCommand(compose("exec", "-T", "web", "/fixture", "read", "/data/order"))
		if probe.await() == 0 {
			out = probe.stdout.text()
			if out == want || strings.Contains(out, "too-early") {
				break
			}
		}
	}
	m42Equal(g.t, out, want)
}

const m42BootProject = "m42-boot"

type m42BootState struct {
	BootTime string
	Before   map[string]string
	IDs      [2]string
	Cursor   int
}

func TestM42Boot(t *testing.T) {
	phase := os.Getenv("SHERT_M42_BOOT")
	if phase == "" {
		t.Skip("set SHERT_M42_BOOT=prepare before reboot or verify after reboot")
	}
	g := m4Gate{gate: newGate(t, "M42")}
	dir := os.Getenv("SHERT_M42_BOOT_DIR")
	if !filepath.IsAbs(dir) || filepath.Clean(dir) != dir || dir == "/" {
		t.Fatal("set SHERT_M42_BOOT_DIR to a clean absolute path in the guest artifacts directory")
	}
	g.m41Installed()
	g.store = filepath.Join(dir, "store")
	switch phase {
	case "prepare":
		g.m42BootPrepare(dir)
	case "verify":
		g.m42BootVerify(dir)
	default:
		t.Fatal("set SHERT_M42_BOOT=prepare before reboot or verify after reboot")
	}
}

func (g m4Gate) m42BootPrepare(dir string) {
	t := g.t
	must(t, os.Mkdir(dir, 0700))
	bootTime, _ := g.check(0, "/sbin/sysctl", "-n", "kern.boottime")
	state := m42BootState{BootTime: bootTime, Before: g.hostResources()}
	ctx := g.m42Context()
	compose := g.compose(dir, m42BootProject, false)
	t.Cleanup(func() {
		if t.Failed() {
			g.run(0, compose("down", "-v"))
		}
	})
	write(t, dir, "compose.yaml", m42Stack(ctx, "probe-image", ""))
	g.run(0, compose("up", "--build", "-d"))
	g.m42WaitPS(compose, "backend", "healthy")
	g.m42Order(compose, 1)
	state.IDs = g.projectIDs(m42BootProject)
	state.Cursor = len(g.m41Events())
	must(t, os.Remove(filepath.Join(dir, "compose.yaml")))
	data, err := json.MarshalIndent(state, "", "  ")
	must(t, err)
	must(t, os.WriteFile(filepath.Join(dir, "state.json"), data, 0600))
	g.logf("configure shert_projects_list=%s and shert_projects_root=%s before reboot", m42BootProject, g.store)
}

func (g m4Gate) m42BootVerify(dir string) {
	t := g.t
	data, err := os.ReadFile(filepath.Join(dir, "state.json"))
	must(t, err)
	var state m42BootState
	must(t, json.Unmarshal(data, &state))
	bootTime, _ := g.check(0, "/sbin/sysctl", "-n", "kern.boottime")
	if bootTime == state.BootTime {
		t.Fatal("guest has not rebooted since prepare")
	}
	if _, err := os.Lstat(filepath.Join(dir, "compose.yaml")); !os.IsNotExist(err) {
		t.Fatalf("reboot test retained the Compose source: %v", err)
	}
	for key, want := range map[string]string{
		"shert_projects_enable": "YES", "shert_projects_root": g.store, "shert_projects_list": m42BootProject,
	} {
		out, _ := g.check(0, "/usr/sbin/sysrc", "-n", key)
		m42Equal(t, strings.TrimSpace(out), want)
	}
	compose := g.compose(dir, m42BootProject, false)
	g.m42WaitPS(compose, "backend", "healthy")
	g.m42Order(compose, 2)
	if got := g.projectIDs(m42BootProject); got != state.IDs {
		t.Fatalf("reboot replaced prepared containers: %v -> %v", state.IDs, got)
	}
	g.m41RequireEvents(state.Cursor, []m41Event{
		{Action: "stop", ID: state.IDs[1]}, {Action: "stop", ID: state.IDs[0]},
		{Action: "start", ID: state.IDs[0]}, {Action: "start", ID: state.IDs[1]},
	})
	g.check(0, "/usr/sbin/service", "shert_projects", "stop")
	g.m41Exited(state.IDs)
	g.run(0, compose("down", "-v"))
	g.m41CompareHost(state.Before, true)
}
