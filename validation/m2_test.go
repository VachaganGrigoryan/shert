package validation

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"runtime"
	"slices"
	"strings"
	"testing"
	"time"
)

// readmeDockerfile is the unchanged Alpine recipe from README.md.
const readmeDockerfile = `FROM alpine:3.24.4
RUN apk add --no-cache curl ca-certificates
CMD ["curl", "--version"]
`

func TestM2(t *testing.T) {
	g := newGate(t, "M2")
	arch := runtime.GOARCH
	url := os.Getenv("SHERT_M2_HTTPS_URL")
	if url == "" {
		url = "https://www.freebsd.org/"
	}
	g.networkSetup()
	reg := startRegistry(t)

	// The compat image, published to the loopback registry and mapped by digest.
	recipe, err := filepath.Abs(filepath.Join("..", "images", "alpine-3.24.4"))
	must(t, err)
	compatTag := reg + "/shert/alpine:3.24.4"
	g.shert(0, "build", "--network", "bridge", "-t", compatTag, recipe)
	pushed, _ := g.shert(0, "push", compatTag)
	compat := registryImage(t, compatTag, true)
	compatDigest := digest(t, compat)
	if strings.TrimSpace(pushed) != compatDigest {
		t.Fatalf("push reported %q, registry has %s", pushed, compatDigest)
	}
	target := reg + "/shert/alpine@" + compatDigest
	rules := fmt.Sprintf("version = 1\n[[image]]\nfrom = \"alpine:3.24.4\"\ntargets = { %s = %q }\n", arch, target)
	revision := fmt.Sprintf("project:sha256:%x", sha256.Sum256([]byte(rules)))
	fixture := func(dockerfile string) string {
		ctx := t.TempDir()
		write(t, ctx, "Dockerfile", dockerfile)
		write(t, ctx, "shert-images.toml", rules)
		return ctx
	}

	// The unchanged README Dockerfile.
	ctx := fixture(readmeDockerfile)
	alpineTag := reg + "/m2/alpine-curl:latest"
	_, stderr := g.shert(0, "build", "--network", "bridge", "-f", filepath.Join(ctx, "Dockerfile"), "-t", alpineTag, ctx)
	mappedLine := fmt.Sprintf("mapped alpine:3.24.4 -> %s (freebsd/%s)", target, arch)
	if !strings.Contains(stderr, mappedLine) {
		t.Fatalf("build did not report %q: %s", mappedLine, stderr)
	}
	g.shert(0, "push", alpineTag)
	built := registryImage(t, alpineTag, true)
	alpineDigest := digest(t, built)
	manifest, err := built.Manifest()
	must(t, err)
	want := map[string]string{
		"dev.shert.mapping.requested":          "alpine:3.24.4",
		"dev.shert.mapping.resolved":           target,
		"dev.shert.mapping.platform":           "freebsd/" + arch,
		"dev.shert.mapping.revision":           revision,
		"org.opencontainers.image.base.digest": compatDigest,
	}
	for key, value := range want {
		if manifest.Annotations[key] != value {
			t.Fatalf("annotation %s = %q, want %q (all: %v)", key, manifest.Annotations[key], value, manifest.Annotations)
		}
	}
	config, err := built.ConfigFile()
	must(t, err)
	if config.OS != "freebsd" || config.Architecture != arch {
		t.Fatalf("image declares %s/%s, want freebsd/%s", config.OS, config.Architecture, arch)
	}
	g.checkLayer(compat, built)

	// The runtime jail reaches the HTTPS fixture only with --network bridge.
	code, stderr := g.shert(0, "run", "--network", "bridge", alpineTag, "curl", "-fsS", "-o", "/dev/null", "-w", "%{http_code}", url)
	if code != "200" {
		t.Fatalf("curl %s returned HTTP %q", url, code)
	}
	id := containerID(t, stderr)
	if state, _ := g.shert(0, "inspect", id); !strings.Contains(state, `"network": "bridge"`) {
		t.Fatalf("inspect does not record the network mode: %s", state)
	}
	g.shert(0, "rm", id)
	g.shert(failure, "run", "--network", "none", "--rm", alpineTag, "curl", "-fsS", "-o", "/dev/null", url)
	if version, _ := g.shert(0, "run", "--rm", alpineTag); !strings.Contains(version, "curl ") {
		t.Fatalf("unexpected CMD output %q", version)
	}

	// ARG before FROM, with and without an override.
	argCtx := fixture("ARG BASE=alpine:3.24.4\nFROM $BASE\nRUN test -x /usr/local/bin/apk\n")
	for _, build := range []struct {
		tag, requested string
		args           []string
	}{
		{"default", "alpine:3.24.4", nil},
		{"override", "docker.io/library/alpine:3.24.4", []string{"--build-arg", "BASE=docker.io/library/alpine:3.24.4"}},
	} {
		tag := reg + "/m2/arg:" + build.tag
		g.shert(0, append(append([]string{"build"}, build.args...), "-t", tag, argCtx)...)
		g.shert(0, "push", tag)
		manifest, err := registryImage(t, tag, true).Manifest()
		must(t, err)
		if manifest.Annotations["dev.shert.mapping.resolved"] != target ||
			manifest.Annotations["dev.shert.mapping.requested"] != build.requested {
			t.Fatalf("ARG build %s resolved %v", build.tag, manifest.Annotations)
		}
	}
	_, stderr = g.shert(0, "build", "--build-arg", "FOO=1", "-t", reg+"/m2/arg:unused", argCtx)
	if !strings.Contains(stderr, "warning: build argument(s) FOO were not consumed") {
		t.Fatalf("missing unused build argument warning: %s", stderr)
	}

	// Unmapped references fail before any build step and leave the tag absent.
	absent := reg + "/m2/negative:base"
	for _, from := range []string{"alpine:3.20", "alpine@sha256:" + strings.Repeat("0", 64), "quay.io/library/alpine:3.24.4"} {
		_, stderr := g.shert(125, "build", "-t", absent, fixture("FROM "+from+"\nRUN true\n"))
		if !strings.Contains(stderr, "pull base image "+from) {
			t.Fatalf("unmapped %s failed without naming it: %s", from, stderr)
		}
		if from == "alpine:3.20" && (!strings.Contains(stderr, "has no freebsd/"+arch) ||
			!strings.Contains(stderr, "shert-images.toml") || !strings.Contains(stderr, "docker.io/library/alpine:3.24.4")) {
			t.Fatalf("unmapped tag error is not actionable: %s", stderr)
		}
		if _, stderr := g.shert(125, "push", absent); !strings.Contains(stderr, "absent from the local store") {
			t.Fatalf("failed build created %s: %s", absent, stderr)
		}
	}

	// Unsupported apk use fails in the shim and keeps the existing tag.
	for _, command := range []string{
		"apk add curl",
		"apk add --no-cache -U curl",
		"apk add --no-cache curl=8.0",
		"apk add --no-cache curl wget",
	} {
		_, stderr := g.shert(125, "build", "--network", "bridge", "-t", alpineTag, fixture("FROM alpine:3.24.4\nRUN "+command+"\n"))
		if !strings.Contains(stderr, "apk: ") {
			t.Fatalf("%q did not fail in the apk shim: %s", command, stderr)
		}
		g.shert(0, "push", alpineTag)
		if digest(t, registryImage(t, alpineTag, true)) != alpineDigest {
			t.Fatalf("failed %q build replaced %s", command, alpineTag)
		}
	}

	g.leakCheck(fixture("FROM alpine:3.24.4\nRUN echo ready; sleep 600\n"))
}

// networkSetup prepares a disposable test guest for --network bridge without editing /etc.
func (g gate) networkSetup() {
	g.logf("test guest network setup: load pf, if_bridge and if_epair, enable IPv4 forwarding")
	g.check(0, "/sbin/kldload", "-n", "pf", "if_bridge", "if_epair")
	g.check(0, "/sbin/sysctl", "net.inet.ip.forwarding=1")
	info, _ := g.check(0, "/sbin/pfctl", "-s", "info")
	if strings.Contains(info, "Status: Enabled") {
		if nat, _ := g.check(0, "/sbin/pfctl", "-s", "nat"); !strings.Contains(nat, `nat-anchor "shert/*"`) {
			g.t.Fatal(`pf is enabled without the Shert anchors; add these lines to /etc/pf.conf, run "pfctl -f /etc/pf.conf" and rerun:
nat-anchor "shert/*"
anchor "shert/*"`)
		}
		g.logf("pf is enabled with the shert/* anchors; leaving its ruleset unchanged")
		return
	}
	g.logf("pf is disabled: loading a test ruleset with the shert/* anchors and pass all, then enabling pf")
	rules := filepath.Join(g.t.TempDir(), "pf.conf")
	must(g.t, os.WriteFile(rules, []byte("nat-anchor \"shert/*\"\nanchor \"shert/*\"\npass all\n"), 0600))
	g.check(0, "/sbin/pfctl", "-f", rules)
	g.check(0, "/sbin/pfctl", "-e")
}

// checkLayer asserts the build's only new layer carries no package caches, catalogs or DNS file.
func (g gate) checkLayer(base, built remoteImage) {
	baseLayers, err := base.Layers()
	must(g.t, err)
	layers, err := built.Layers()
	must(g.t, err)
	if len(layers) != len(baseLayers)+1 {
		g.t.Fatalf("build has %d layers, want %d", len(layers), len(baseLayers)+1)
	}
	blob, err := layers[len(layers)-1].Uncompressed()
	must(g.t, err)
	defer blob.Close()
	archive := tar.NewReader(blob)
	var names []string
	for {
		header, err := archive.Next()
		if errors.Is(err, io.EOF) {
			break
		}
		must(g.t, err)
		name := strings.TrimPrefix(path.Clean("/"+header.Name), "/")
		names = append(names, name)
		if strings.HasPrefix(name, "var/cache/pkg/") || name == "var/db/pkg/repos" ||
			strings.HasPrefix(name, "var/db/pkg/repos/") || name == "etc/resolv.conf" || name == "etc/.wh.resolv.conf" {
			g.t.Fatalf("build layer contains %s", name)
		}
	}
	fmt.Fprintf(g.evidence, "# new layer entries\n%s\n", strings.Join(names, "\n"))
}

var instanceJail = regexp.MustCompile(`^shert-[0-9a-f]{32}$`)

// leakCheck kills a bridge build mid-RUN and checks that recovery removes only its resources.
func (g gate) leakCheck(ctx string) {
	baselineEpairs := g.shertEpairs()
	baselineJails := g.shertJails()
	created, _ := g.check(0, "/sbin/ifconfig", "epair", "create", "description", "shert-m2-unrelated", "up")
	unrelated := strings.TrimSpace(created)
	defer g.check(0, "/sbin/ifconfig", unrelated, "destroy")

	tag := "m2-killed"
	cmd := exec.Command(g.command, "--root", g.store, "build", "--network", "bridge", "-t", tag, ctx)
	out, err := os.CreateTemp(g.t.TempDir(), "stdout")
	must(g.t, err)
	defer out.Close()
	cmd.Stdout, cmd.Stderr = out, out
	must(g.t, cmd.Start())
	defer func() {
		if cmd.ProcessState == nil {
			_ = cmd.Process.Kill()
			_ = cmd.Wait()
		}
	}()
	for expiry := time.Now().Add(5 * time.Minute); ; time.Sleep(100 * time.Millisecond) {
		data, err := os.ReadFile(out.Name())
		must(g.t, err)
		if bytes.Contains(data, []byte("ready\n")) {
			break
		}
		if time.Now().After(expiry) {
			g.t.Fatalf("build did not reach its RUN: %s", data)
		}
	}
	if len(g.shertEpairs()) <= len(baselineEpairs) || len(g.shertJails()) <= len(baselineJails) {
		g.t.Fatal("the running bridge build has no tagged epair or jail")
	}
	must(g.t, cmd.Process.Kill())
	_ = cmd.Wait()
	data, _ := os.ReadFile(out.Name())
	fmt.Fprintf(g.evidence, "%q\nkilled\n%s\n", cmd.Args, data)

	// Any engine command recovers first; the killed build published nothing.
	if _, stderr := g.shert(125, "push", tag); !strings.Contains(stderr, "absent from the local store") {
		g.t.Fatalf("killed build published %s: %s", tag, stderr)
	}
	if epairs := g.shertEpairs(); !slices.Equal(epairs, baselineEpairs) {
		g.t.Fatalf("recovery changed Shert epairs from %v to %v", baselineEpairs, epairs)
	}
	if jails := g.shertJails(); !slices.Equal(jails, baselineJails) {
		g.t.Fatalf("recovery changed Shert jails from %v to %v", baselineJails, jails)
	}
	g.check(0, "/sbin/ifconfig", unrelated)
}

// shertEpairs lists host-side epairs whose description marks Shert ownership.
func (g gate) shertEpairs() []string {
	names, _ := g.check(0, "/sbin/ifconfig", "-l")
	var owned []string
	for _, name := range strings.Fields(names) {
		if !strings.HasPrefix(name, "epair") {
			continue
		}
		if info, _ := g.check(0, "/sbin/ifconfig", name); strings.Contains(info, "description: shert:") {
			owned = append(owned, name)
		}
	}
	slices.Sort(owned)
	return owned
}

func (g gate) shertJails() []string {
	names, _ := g.check(0, "/usr/sbin/jls", "-d", "name")
	var owned []string
	for _, name := range strings.Fields(names) {
		if instanceJail.MatchString(name) {
			owned = append(owned, name)
		}
	}
	slices.Sort(owned)
	return owned
}
