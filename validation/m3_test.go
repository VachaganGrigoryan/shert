package validation

import (
	"context"
	"encoding/pem"
	"fmt"
	"net"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestM3(t *testing.T) {
	g := newGate(t, "M3")
	if archive := os.Getenv("SHERT_M3_BASE_ARCHIVE"); archive != "" {
		g.shert(0, "load", "-i", archive)
	} else {
		g.shert(0, "pull", base)
	}
	t.Run("build-and-archive", func(t *testing.T) {
		g := g
		g.t = t
		ctx, extra := t.TempDir(), t.TempDir()
		write(t, extra, "payload", "named context\n")
		write(t, ctx, "input", "main context\n")
		write(t, ctx, "Dockerfile", "FROM "+base+" AS kept\n"+
			"ARG MESSAGE=from-arg\nRUN printf '%s\\n' \"$MESSAGE\" >/built\n"+
			"FROM "+base+" AS unused\nRUN exit 29\n"+
			"FROM "+base+" AS final\nCOPY --from=kept /built /built\n"+
			"COPY --from=extra payload /extra\nCOPY input /input\n"+
			"RUN --mount=type=bind,target=/inputs test -f /inputs/input\n"+
			"RUN --mount=type=tmpfs,target=/temporary touch /temporary/temporary-file\n"+
			"LABEL purpose=m3\nENTRYPOINT [\"/bin/cat\"]\nCMD [\"/built\",\"/extra\",\"/input\"]\n")
		args := []string{"build", "--build-context", "extra=" + extra, "-t", "m3-output", ctx}
		built, _ := g.shert(0, args...)
		out, stderr := g.shert(0, args...)
		if out != built || !strings.Contains(stderr, "cached stage") {
			t.Fatalf("expected cache reuse, got manifest %q and stderr %q", out, stderr)
		}
		out, _ = g.shert(0, "run", "--rm", "m3-output")
		if out != "from-arg\nnamed context\nmain context\n" {
			t.Fatalf("unexpected stage output %q", out)
		}
		out, _ = g.shert(0, "run", "--entrypoint", "/bin/sh", "--rm", "m3-output",
			"-c", "test ! -e /inputs && test ! -e /temporary")
		archive := filepath.Join(t.TempDir(), "image.tar")
		g.shert(0, "tag", "m3-output", "m3-saved")
		g.shert(0, "save", "-o", archive, "m3-saved")
		g.shert(0, "rmi", "m3-saved")
		g.shert(0, "load", "-i", archive)
		out, _ = g.shert(0, "images")
		if !strings.Contains(out, "m3-saved") {
			t.Fatal("loaded image reference is missing")
		}
		g.shert(0, "build", "--target", "kept", "--platform", "freebsd/"+runtime.GOARCH,
			"--build-arg", "MESSAGE=targeted", "-t", "m3-target", ctx)
		out, _ = g.shert(0, "run", "--rm", "m3-target", "/bin/cat", "/built")
		if out != "targeted\n" {
			t.Fatalf("unexpected targeted build output %q", out)
		}
		previous, _ := g.shert(0, "images")
		g.shert(125, "build", "--target", "unused", "-t", "m3-output", ctx)
		current, _ := g.shert(0, "images")
		if previous != current {
			t.Fatal("failed build changed image references")
		}
		_, stderr = g.shert(0, "build", "--no-cache", "--target", "kept", "-t", "m3-target", ctx)
		if strings.Contains(stderr, "cached stage") {
			t.Fatalf("--no-cache reused a stage: %s", stderr)
		}
	})

	t.Run("persistent-build-cache-mount", func(t *testing.T) {
		g := g
		g.t = t
		ctx := t.TempDir()
		write(t, ctx, "Dockerfile", "FROM "+base+"\n"+
			"RUN --mount=type=cache,id=m3-cache,target=/m3-cache,sharing=locked "+
			"if [ -f /m3-cache/value ]; then echo reused >/cache-result; "+
			"else echo first >/cache-result; touch /m3-cache/value; fi\n"+
			"CMD [\"/bin/cat\",\"/cache-result\"]\n")
		for _, expected := range []string{"first\n", "reused\n"} {
			g.shert(0, "build", "-t", "m3-cache-test", ctx)
			out, _ := g.shert(0, "run", "--rm", "m3-cache-test")
			if out != expected {
				t.Fatalf("cache mount output %q, want %q", out, expected)
			}
		}
		g.shert(0, "run", "--rm", "m3-cache-test", "/bin/sh", "-c", "test ! -e /m3-cache")
	})

	t.Run("native-scratch", func(t *testing.T) {
		g := g
		g.t = t
		ctx := t.TempDir()
		write(t, ctx, "identity.c", `#include <stdio.h>
#include <unistd.h>
int main(void) { printf("%d:%d\n", (int)getuid(), (int)getgid()); return 0; }
`)
		g.check(0, "/usr/bin/cc", "-static", "-o", filepath.Join(ctx, "identity"), filepath.Join(ctx, "identity.c"))
		write(t, ctx, "Shertfile", "FROM scratch\nCOPY identity /identity\nUSER 123:456\nENTRYPOINT [\"/identity\"]\n")
		g.shert(0, "build", "-t", "m3-scratch", ctx)
		out, _ := g.shert(0, "run", "--rm", "m3-scratch")
		if out != "123:456\n" {
			t.Fatalf("scratch credentials got %q", out)
		}
	})

	t.Run("authenticated-registry", func(t *testing.T) {
		g := g
		g.t = t
		handler := registryHandler()
		server := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			user, pass, ok := r.BasicAuth()
			if !ok || user != "fixture" || pass != "fixture-password" {
				w.Header().Set("WWW-Authenticate", `Basic realm="Shert M3"`)
				w.WriteHeader(http.StatusUnauthorized)
				return
			}
			handler.ServeHTTP(w, r)
		}))
		defer server.Close()
		cert := filepath.Join(t.TempDir(), "registry.pem")
		must(t, os.WriteFile(cert, pem.EncodeToMemory(&pem.Block{
			Type: "CERTIFICATE", Bytes: server.Certificate().Raw,
		}), 0600))
		t.Setenv("SSL_CERT_FILE", cert)
		host := strings.TrimPrefix(server.URL, "https://")
		login := func(password string) error {
			args := []string{"--root", g.store, "login", "--username", "fixture", "--password-stdin", host}
			cmd := exec.Command(g.command, args...)
			cmd.Stdin = strings.NewReader(password + "\n")
			out, err := cmd.CombinedOutput()
			g.logf("%q: %v %s", args, err, out)
			return err
		}
		if login("incorrect") == nil {
			t.Fatal("registry accepted incorrect credentials")
		}
		must(t, login("fixture-password"))
		ref := host + "/shert/m3:authenticated"
		g.shert(0, "tag", "m3-scratch", ref)
		g.shert(0, "push", ref)
		g.shert(0, "rmi", ref)
		g.shert(0, "pull", ref)
		g.shert(0, "logout", host)
	})

	t.Run("lifecycle-and-volumes", func(t *testing.T) {
		g := g
		g.t = t
		g.shert(0, "volume", "create", "m3-data")
		id, _ := g.shert(0, "create", "--name", "m3-writer", "-v", "m3-data:/data",
			base, "/bin/sh", "-c", "echo retained >/data/file; exit 13")
		id = strings.TrimSpace(id)
		g.shert(13, "start", "-a", "m3-writer")
		out, _ := g.shert(0, "wait", id)
		if strings.TrimSpace(out) != "13" {
			t.Fatalf("wait returned %q", out)
		}
		g.shert(125, "volume", "rm", "m3-data")
		g.shert(0, "rm", "m3-writer")
		out, _ = g.shert(0, "run", "--rm", "-v", "m3-data:/data:ro", base, "/bin/cat", "/data/file")
		if out != "retained\n" {
			t.Fatalf("volume contents got %q", out)
		}
		g.shert(0, "volume", "rm", "m3-data")
		g.shert(0, "run", "-d", "--name", "m3-sleeper", base, "/bin/sleep", "3600")
		g.shert(0, "exec", "m3-sleeper", "/usr/bin/true")
		g.shert(0, "kill", "m3-sleeper")
		out, _ = g.shert(0, "wait", "m3-sleeper")
		if strings.TrimSpace(out) != "137" {
			t.Fatalf("signal exit got %q", out)
		}
		g.shert(0, "rm", "m3-sleeper")
	})

	t.Run("terminal-detach-and-reattach", func(t *testing.T) {
		g := g
		g.t = t
		const name = "m3-tty"
		g.shert(0, "run", "-dit", "--name", name, base, "/bin/sh", "-c",
			`test -t 0 && test -t 1 || exit 33; read first; echo "first:$first"; read second; echo "second:$second"; exit 14`)
		t.Cleanup(func() {
			g.shert(0, "stop", name)
			g.shert(0, "rm", name)
		})
		attach := func(input string, wanted int) string {
			ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
			defer cancel()
			args := []string{"--root", g.store, "attach", name}
			cmd := exec.CommandContext(ctx, g.command, args...)
			cmd.Stdin = strings.NewReader(input)
			output, err := cmd.CombinedOutput()
			if cmd.ProcessState == nil {
				t.Fatal(err)
			}
			code := cmd.ProcessState.ExitCode()
			g.logf("%q exit=%d %s", args, code, output)
			if code != wanted {
				t.Fatalf("attach exit %d, want %d: %v\n%s", code, wanted, err, output)
			}
			return string(output)
		}
		attach("one\n\x10\x11", 0)
		out, _ := g.shert(0, "inspect", name)
		if !strings.Contains(out, `"state": "running"`) {
			t.Fatalf("detach stopped the workload: %s", out)
		}
		out = attach("two\n", 14)
		if !strings.Contains(out, "first:one") || !strings.Contains(out, "second:two") {
			t.Fatalf("terminal output %q", out)
		}
	})

	t.Run("named-network-and-local-ports", func(t *testing.T) {
		g := g
		g.t = t
		ctx := t.TempDir()
		write(t, ctx, "listen.go", `package main
import ("io"; "net")
func main() {
    for _, endpoint := range []struct { family, address string }{{"4", "0.0.0.0:9876"}, {"6", "[::]:9876"}} {
        tcp, err := net.Listen("tcp"+endpoint.family, endpoint.address); if err != nil { panic(err) }
        udp, err := net.ListenPacket("udp"+endpoint.family, endpoint.address); if err != nil { panic(err) }
        go func() { for { conn, err := tcp.Accept(); if err != nil { panic(err) }; go func() { defer conn.Close(); _, _ = io.Copy(conn, conn) }() } }()
        go func() { b := make([]byte, 1024); for { n, peer, err := udp.ReadFrom(b); if err != nil { panic(err) }; _, _ = udp.WriteTo(b[:n], peer) } }()
    }
    select {}
}
`)
		cmd := filepath.Join(ctx, "listen")
		g.check(0, "/usr/bin/env", "CGO_ENABLED=0", "go", "build", "-o", cmd, filepath.Join(ctx, "listen.go"))
		write(t, ctx, "Dockerfile", "FROM "+base+"\nCOPY listen /listen\nCMD [\"/listen\"]\n")
		g.shert(0, "build", "-t", "m3-network-payload", ctx)
		g.shert(0, "network", "create", "--subnet", "10.242.137.0/29", "m3-network")
		t.Cleanup(func() {
			g.shert(0, "network", "rm", "m3-network")
		})
		port := freeTCPPort(t)
		run := []string{"run", "-d", "--name", "m3-listener", "--network", "m3-network"}
		for _, ip := range []string{"127.0.0.1", "[::1]"} {
			for _, protocol := range []string{"tcp", "udp"} {
				run = append(run, "-p", fmt.Sprintf("%s:%d:9876/%s", ip, port, protocol))
			}
		}
		g.shert(0, append(run, "m3-network-payload")...)
		t.Cleanup(func() {
			g.shert(0, "stop", "m3-listener")
			g.shert(0, "rm", "m3-listener")
		})
		g.shert(125, "network", "rm", "m3-network")
		for _, protocol := range []string{"tcp", "udp"} {
			echoPort(t, protocol+"4", fmt.Sprintf("127.0.0.1:%d", port))
			echoPort(t, protocol+"6", fmt.Sprintf("[::1]:%d", port))
		}
		g.shert(0, "run", "--rm", "--network", "m3-network", base, "/bin/sh", "-c",
			"getent hosts m3-listener.shert")
	})
	t.Run("external-peer", func(t *testing.T) {
		g := g
		g.t = t
		g.peerNetwork(base)
	})

}

func freeTCPPort(t *testing.T) int {
	t.Helper()
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	must(t, err)
	defer listener.Close()
	return listener.Addr().(*net.TCPAddr).Port
}

func echoPort(t *testing.T, protocol, address string) {
	t.Helper()
	var last error
	for range 12 {
		conn, err := net.DialTimeout(protocol, address, 250*time.Millisecond)
		if err == nil {
			_ = conn.SetDeadline(time.Now().Add(250 * time.Millisecond))
			if _, err = conn.Write([]byte("m3-echo")); err == nil {
				var buf [32]byte
				var n int
				n, err = conn.Read(buf[:])
				if err == nil && string(buf[:n]) != "m3-echo" {
					err = fmt.Errorf("unexpected echo %q", buf[:n])
				}
			}
			_ = conn.Close()
		}
		if err == nil {
			return
		}
		last = err
		time.Sleep(150 * time.Millisecond)
	}
	t.Fatal(last)
}
