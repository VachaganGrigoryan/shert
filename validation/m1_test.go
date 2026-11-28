package validation

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/google/go-containerregistry/pkg/name"
	"github.com/google/go-containerregistry/pkg/registry"
	"github.com/google/go-containerregistry/pkg/v1"
	"github.com/google/go-containerregistry/pkg/v1/remote"
)

const base = "ghcr.io/freebsd/freebsd-notoolchain:15.1"

type gate struct {
	t        *testing.T
	command  string
	store    string
	evidence *os.File
}

func TestM1(t *testing.T) {
	g := newGate(t, "M1")
	versions, _ := g.check(0, "/bin/freebsd-version", "-kru")
	for _, version := range strings.Fields(versions) {
		if !strings.HasPrefix(version, "15.1-RELEASE") {
			t.Fatalf("expected a FreeBSD 15.1 guest, got %q", versions)
		}
	}
	g.check(0, "uname", "-m")
	g.check(0, "rustc", "--version")
	g.check(0, "go", "version")
	g.shert(0, "version")

	baseDigest, _ := g.shert(0, "pull", base)
	image := registryImage(t, base, false)
	if strings.TrimSpace(baseDigest) != digest(t, image) {
		t.Fatalf("Shert selected a different platform manifest: %s", baseDigest)
	}
	userland, _ := g.shert(0, "run", "--rm", base, "/bin/freebsd-version", "-u")
	if !strings.HasPrefix(userland, "15.1-RELEASE") {
		t.Fatalf("unexpected jailed userland %q", userland)
	}

	ctx := t.TempDir()
	recipe := "FROM " + base + "\nENV GREETING=hello\nWORKDIR /m1\nCOPY payload/ ./\n" +
		"RUN test ! -e omitted && test \"$PWD\" = /m1 && chmod 711 /\n" +
		"RUN [\"/bin/rm\",\"/etc/shells\"]\nCMD [\"/bin/cat\",\"/m1/keep\"]\n"
	write(t, ctx, "Shertfile", recipe)
	write(t, ctx, ".dockerignore", "payload\n")
	write(t, ctx, "Dockerfile.dockerignore", "payload/omitted\n")
	write(t, ctx, "Shertfile.dockerignore", "payload\n!payload/keep\n")
	write(t, ctx, "payload/keep", "hello from FreeBSD\n")
	write(t, ctx, "payload/omitted", "skip me\n")
	write(t, ctx, "Dockerfile", "INVALID default selection must prefer Shertfile\n")

	reg := startRegistry(t)
	first, second := reg+"/shert:first", reg+"/shert:second"
	g.shert(0, "build", "-t", first, ctx)
	write(t, ctx, "Dockerfile", recipe)
	g.shert(0, "build", "-f", filepath.Join(ctx, "Dockerfile"), "-t", second, ctx)
	g.shert(125, "build", "-f", filepath.Join(ctx, "missing"), "-t", first, ctx)
	g.shert(0, "push", first)
	g.shert(0, "push", second)

	a, b := registryImage(t, first, true), registryImage(t, second, true)
	ac, err := a.ConfigFile()
	must(t, err)
	bc, err := b.ConfigFile()
	must(t, err)
	if ac.OS != "freebsd" || ac.Architecture != runtime.GOARCH ||
		!reflect.DeepEqual(ac.Config, bc.Config) {
		t.Fatalf("published configs differ or select the wrong platform: %v %v", ac.Config, bc.Config)
	}
	for _, img := range []remoteImage{a, b} {
		config, err := img.ConfigFile()
		must(t, err)
		layers, err := img.Layers()
		must(t, err)
		for i, layer := range layers {
			blob, err := layer.Uncompressed()
			must(t, err)
			hash := sha256.New()
			_, err = io.Copy(hash, blob)
			must(t, err)
			must(t, blob.Close())
			if fmt.Sprintf("sha256:%x", hash.Sum(nil)) != config.RootFS.DiffIDs[i].String() {
				t.Fatalf("layer %d DiffID differs from image config", i)
			}
		}
	}
	for _, img := range []remoteImage{a, b} {
		fresh := g
		fresh.store = t.TempDir()
		ref := reg + "/shert@" + digest(t, img)
		fresh.shert(0, "pull", ref)
		body, _ := fresh.shert(0, "run", "--rm", ref)
		if body != "hello from FreeBSD\n" {
			t.Fatalf("unexpected digest-pull output %q", body)
		}
		fresh.shert(0, "run", "--rm", ref, "/bin/sh", "-c", "test ! -e /m1/omitted && test ! -e /etc/shells && test \"$GREETING\" = hello && test \"$(stat -f %Lp /m1/keep)\" = 644 && test \"$(stat -f %Lp /)\" = 711")
	}
	write(t, ctx, "Shertfile", "FROM "+first+"\nCMD printf '%s shell-form\\n' \"$GREETING\"\n")
	g.shert(0, "build", "-t", "shell-cmd", ctx)
	shell, _ := g.shert(0, "run", "--rm", "shell-cmd")
	if shell != "hello shell-form\n" {
		t.Fatalf("unexpected shell-form CMD output %q", shell)
	}
	failed := "FROM " + base + "\nRUN exit 7\n"
	write(t, ctx, "Shertfile", failed)
	g.shert(125, "build", "-t", first, ctx)
	g.shert(0, "push", first)
	if digest(t, registryImage(t, first, true)) != digest(t, a) {
		t.Fatal("failed build replaced previously published tag")
	}
	g.lifecycle(first)
}

// newGate skips unless SHERT_<milestone>=1 and opens the evidence log and a private store.
func newGate(t *testing.T, milestone string) gate {
	if os.Getenv("SHERT_"+milestone) != "1" {
		t.Skipf("set SHERT_%s=1 on the FreeBSD guest", milestone)
	}
	if runtime.GOOS != "freebsd" || (runtime.GOARCH != "amd64" && runtime.GOARCH != "arm64") || os.Geteuid() != 0 {
		t.Fatalf("the %s suite requires root in a FreeBSD amd64 or arm64 guest", milestone)
	}
	binary, err := filepath.Abs(os.Getenv("SHERT_BIN"))
	must(t, err)
	if os.Getenv("SHERT_BIN") == "" {
		t.Fatal("SHERT_BIN must point to the installed pair")
	}
	area := os.Getenv("SHERT_EVIDENCE")
	if area == "" {
		t.Fatal("SHERT_EVIDENCE must point to the guest evidence directory")
	}
	must(t, os.MkdirAll(area, 0755))
	log, err := os.Create(filepath.Join(area, "commands.log"))
	must(t, err)
	t.Cleanup(func() { _ = log.Close() })
	store, err := os.MkdirTemp("", "shert-"+strings.ToLower(milestone)+"-store-")
	must(t, err)
	t.Cleanup(func() {
		// Never have testing.TempDir traverse a store that may still contain a mount.
		if t.Failed() {
			t.Logf("retained store for diagnosis at %s", store)
			return
		}
		mounts, err := exec.Command("/sbin/mount", "-p").Output()
		if err != nil || bytes.Contains(mounts, []byte(store+"/")) {
			t.Errorf("retained store at %s because mount cleanup could not be verified", store)
			return
		}
		must(t, os.RemoveAll(store))
	})
	return gate{t: t, command: binary, store: store, evidence: log}
}

// startRegistry serves a disposable in-memory registry on loopback and returns its host:port.
func startRegistry(t *testing.T) string {
	server := httptest.NewServer(registryHandler())
	t.Cleanup(server.Close)
	return strings.TrimPrefix(server.URL, "http://")
}

func registryHandler() http.Handler {
	handler := registry.New()
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// The in-memory test registry omits the Distribution API's upload Location.
		if repository, _, ok := strings.Cut(r.URL.Path, "/blobs/uploads/"); ok && r.Method == http.MethodPut {
			if digest := r.URL.Query().Get("digest"); digest != "" {
				w.Header().Set("Location", repository+"/blobs/"+digest)
			}
		}
		handler.ServeHTTP(w, r)
	})
}

func (g gate) lifecycle(image string) {
	out, errout := g.shert(13, "run", image, "/bin/sh", "-c", "echo normal; echo diagnostic >&2; exit 13")
	id := containerID(g.t, errout)
	if out != "normal\n" {
		g.t.Fatalf("unexpected output %q", out)
	}
	log, stderr := g.shert(0, "logs", id)
	if log != out || !strings.Contains(stderr, "diagnostic") {
		g.t.Fatalf("unexpected retained logs %q %q", log, stderr)
	}
	state, _ := g.shert(0, "inspect", id)
	var record struct {
		ExitCode int `json:"exit_code"`
	}
	must(g.t, json.Unmarshal([]byte(state), &record))
	if record.ExitCode != 13 {
		g.t.Fatalf("inspect exit code: %s", state)
	}
	g.shert(0, "rm", id)

	_, errout = g.shert(0, "run", "--rm", image)
	g.shert(125, "inspect", containerID(g.t, errout))
	_, errout = g.shert(127, "run", image, "/shert-nonexistent")
	g.shert(0, "rm", containerID(g.t, errout))

	graceful := g.start(image, "trap 'echo stopped; exit 0' TERM; echo ready; while :; do sleep 0.1; done")
	live, _ := g.shert(0, "logs", graceful.id)
	if live != "ready\n" {
		g.t.Fatalf("unexpected live logs %q", live)
	}
	g.shert(0, "stop", graceful.id)
	graceful.wait(0)
	g.shert(0, "rm", graceful.id)

	active := g.start(image, "trap '' TERM; echo ready; while :; do sleep 0.1; done")
	sentinel := g.t.TempDir()
	sentinelName := "shert-m1-sentinel-" + filepath.Base(sentinel)
	g.check(0, "/usr/sbin/jail", "-c", "name="+sentinelName, "path="+sentinel, "persist", "ip4=disable", "ip6=disable")
	defer g.check(0, "/usr/sbin/jail", "-r", sentinelName)
	mount := filepath.Join(sentinel, "unrelated")
	must(g.t, os.Mkdir(mount, 0755))
	g.check(0, "/sbin/mount", "-t", "tmpfs", "tmpfs", mount)
	defer g.check(0, "/sbin/umount", mount)
	orphan := g.start(image, "echo ready; while :; do sleep 0.1; done")
	must(g.t, orphan.cmd.Process.Kill())
	orphan.wait(-1)
	g.shert(0, "inspect", orphan.id)
	g.check(1, "/usr/sbin/jls", "-j", "shert-"+orphan.id, "jid")
	g.check(0, "/usr/sbin/jls", "-j", sentinelName, "jid")
	mounts, _ := g.check(0, "/sbin/mount", "-p")
	if strings.Contains(mounts, "/instances/"+orphan.id+"/rootfs/dev") || !strings.Contains(mounts, mount) {
		g.t.Fatalf("recovery left an orphan mount or removed the sentinel: %s", mounts)
	}
	state, _ = g.shert(0, "inspect", active.id)
	if !strings.Contains(state, "\"running\"") {
		g.t.Fatalf("recovery disturbed active instance: %s", state)
	}
	g.shert(0, "rm", orphan.id)
	g.shert(0, "stop", active.id)
	active.wait(137)
	g.shert(0, "rm", active.id)

	// Reproduce the durable state immediately after a devfs mount returned
	// and before its identity and the jail-create intent could be persisted.
	_, errout = g.shert(0, "run", image)
	id = containerID(g.t, errout)
	instance := filepath.Join(g.store, "instances", id)
	journal := filepath.Join(instance, "state.json")
	data, err := os.ReadFile(journal)
	must(g.t, err)
	var interrupted map[string]any
	must(g.t, json.Unmarshal(data, &interrupted))
	interrupted["devfs"] = "pending"
	interrupted["status"] = "created"
	interrupted["exit_code"] = nil
	data, err = json.Marshal(interrupted)
	must(g.t, err)
	must(g.t, os.WriteFile(journal, data, 0600))
	mounted := filepath.Join(instance, "rootfs", "dev")
	g.check(0, "/sbin/mount", "-t", "devfs", "-oruleset=4", ".", mounted)
	state, _ = g.shert(0, "inspect", id)
	mounts, _ = g.check(0, "/sbin/mount", "-p")
	if !strings.Contains(state, "\"interrupted\"") || strings.Contains(mounts, mounted) || !strings.Contains(mounts, mount) {
		g.t.Fatalf("mount interruption did not recover: %s\n%s", state, mounts)
	}
	g.shert(0, "rm", id)
}

type running struct {
	g   gate
	cmd *exec.Cmd
	id  string
	out *os.File
	err *os.File
}

func (g gate) start(image, script string) running {
	cmd := exec.Command(g.command, "--root", g.store, "run", image, "/bin/sh", "-c", script)
	out, err := os.CreateTemp(g.t.TempDir(), "stdout")
	must(g.t, err)
	stderr, err := os.CreateTemp(g.t.TempDir(), "stderr")
	must(g.t, err)
	cmd.Stdout, cmd.Stderr = out, stderr
	must(g.t, cmd.Start())
	g.t.Cleanup(func() {
		if cmd.ProcessState == nil {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}
		_ = out.Close()
		_ = stderr.Close()
	})
	for expiry := time.Now().Add(2 * time.Minute); time.Now().Before(expiry); time.Sleep(100 * time.Millisecond) {
		data, err := os.ReadFile(out.Name())
		must(g.t, err)
		if bytes.Contains(data, []byte("ready\n")) {
			report, err := os.ReadFile(stderr.Name())
			must(g.t, err)
			return running{g, cmd, containerID(g.t, string(report)), out, stderr}
		}
	}
	report, _ := os.ReadFile(stderr.Name())
	g.t.Fatalf("container did not start: %s", report)
	return running{}
}

func (r running) wait(code int) {
	_ = r.cmd.Wait()
	out, _ := os.ReadFile(r.out.Name())
	stderr, _ := os.ReadFile(r.err.Name())
	fmt.Fprintf(r.g.evidence, "%q\nexit=%d\n%s%s\n", r.cmd.Args, r.cmd.ProcessState.ExitCode(), out, stderr)
	if r.cmd.ProcessState.ExitCode() != code {
		r.g.t.Fatalf("container %s exit %d, want %d: %s%s", r.id, r.cmd.ProcessState.ExitCode(), code, out, stderr)
	}
}

func (g gate) shert(code int, args ...string) (string, string) {
	g.t.Helper()
	return g.check(code, g.command, append([]string{"--root", g.store}, args...)...)
}

func (g gate) check(code int, bin string, args ...string) (string, string) {
	g.t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Minute) // M2 package installs run under emulation
	defer cancel()
	cmd := exec.CommandContext(ctx, bin, args...)
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	if cmd.ProcessState == nil {
		g.t.Fatal(err)
	}
	status := cmd.ProcessState.ExitCode()
	fmt.Fprintf(g.evidence, "%q\nexit=%d\n%s%s\n", cmd.Args, status, stdout.String(), stderr.String())
	if status != code && (code != failure || status == 0) {
		g.t.Fatalf("%q exit %d, want %d: %v\n%s%s", cmd.Args, status, code, err, &stdout, &stderr)
	}
	return stdout.String(), stderr.String()
}

// failure as the expected exit code of check or shert accepts any non-zero status.
const failure = -1000

// logf records a gate step in commands.log and the test transcript.
func (g gate) logf(format string, args ...any) {
	g.t.Helper()
	message := fmt.Sprintf(format, args...)
	fmt.Fprintf(g.evidence, "# %s\n", message)
	g.t.Log(message)
}

func containerID(t *testing.T, stderr string) string {
	t.Helper()
	for _, line := range strings.Split(stderr, "\n") {
		if value, ok := strings.CutPrefix(line, "container_id="); ok {
			return value
		}
	}
	t.Fatalf("missing container ID: %q", stderr)
	return ""
}

func write(t *testing.T, root, path, text string) {
	t.Helper()
	target := filepath.Join(root, path)
	must(t, os.MkdirAll(filepath.Dir(target), 0755))
	must(t, os.WriteFile(target, []byte(text), 0644))
}

func must(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

type remoteImage = v1.Image

func registryImage(t *testing.T, ref string, insecure bool) remoteImage {
	t.Helper()
	var options []name.Option
	if insecure {
		options = append(options, name.Insecure)
	}
	reference, err := name.ParseReference(ref, options...)
	must(t, err)
	image, err := remote.Image(reference, remote.WithPlatform(v1.Platform{OS: "freebsd", Architecture: runtime.GOARCH}))
	must(t, err)
	return image
}

func digest(t *testing.T, img remoteImage) string {
	t.Helper()
	manifest, err := img.RawManifest()
	must(t, err)
	return fmt.Sprintf("sha256:%x", sha256.Sum256(manifest))
}
