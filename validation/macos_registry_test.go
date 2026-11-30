package validation

import (
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/google/go-containerregistry/pkg/name"
	"github.com/google/go-containerregistry/pkg/v1"
	"github.com/google/go-containerregistry/pkg/v1/empty"
	"github.com/google/go-containerregistry/pkg/v1/mutate"
	"github.com/google/go-containerregistry/pkg/v1/remote"
)

func TestDarwinRegistry(t *testing.T) {
	binary := os.Getenv("SHERT_MACOS_REGISTRY_BINARY")
	if binary == "" {
		t.Skip("set SHERT_MACOS_REGISTRY_BINARY to a built Shert with its adjacent frontend")
	}
	if runtime.GOOS != "darwin" || runtime.GOARCH != "arm64" || os.Geteuid() == 0 {
		t.Fatal("the Darwin registry gate requires an Apple Silicon regular user")
	}
	t.Setenv("SHERT_EXPERIMENTAL_DARWIN", "1")
	binary, err := filepath.Abs(binary)
	must(t, err)
	root := t.TempDir()
	g := gate{t: t, command: binary, store: filepath.Join(root, "source-store"), evidence: os.Stdout}
	g.check(0, "/usr/bin/sw_vers")
	g.check(0, "/usr/bin/shasum", "-a", "256", binary)
	registry := startRegistry(t)
	context := t.TempDir()
	hello, err := filepath.Abs("macos/hello.c")
	must(t, err)
	g.check(0, "/usr/bin/clang", "-arch", "arm64", "-o", filepath.Join(context, "hello"), hello)
	write(t, context, "Shertfile", "FROM scratch\nCOPY hello /bin/hello\nCMD [\"/bin/hello\", \"say\"]\n")
	darwinRef := registry + "/native:darwin"
	g.shert(0, "build", "-t", darwinRef, context)
	out, _ := g.shert(0, "push", darwinRef)
	digest := strings.TrimSpace(out)
	darwinImage := registryImage(t, darwinRef, true)
	linuxImage, err := mutate.ConfigFile(empty.Image, &v1.ConfigFile{
		OS: "linux", Architecture: "arm64", RootFS: v1.RootFS{Type: "layers", DiffIDs: []v1.Hash{}},
	})
	must(t, err)
	linuxRef := registry + "/native:linux"
	linuxTag, err := name.NewTag(linuxRef, name.Insecure)
	must(t, err)
	must(t, remote.Write(linuxTag, linuxImage))
	mixedRef := registry + "/native:mixed"
	mixedTag, err := name.NewTag(mixedRef, name.Insecure)
	must(t, err)
	index := mutate.AppendManifests(empty.Index,
		mutate.IndexAddendum{Add: linuxImage, Descriptor: v1.Descriptor{
			Platform: &v1.Platform{OS: "linux", Architecture: "arm64"},
		}},
		mutate.IndexAddendum{Add: darwinImage, Descriptor: v1.Descriptor{
			Platform: &v1.Platform{OS: "darwin", Architecture: "arm64"},
		}},
	)
	must(t, remote.WriteIndex(mixedTag, index))

	g.store = filepath.Join(root, "pull-store")
	g.shert(0, "manifest", "inspect", mixedRef)
	pulled, _ := g.shert(0, "pull", mixedRef)
	if strings.TrimSpace(pulled) != digest {
		t.Fatalf("pulled %q, expected %q", pulled, digest)
	}
	_, rejected := g.shert(125, "pull", linuxRef)
	if !strings.Contains(rejected, "expected darwin/arm64, got linux/arm64") {
		t.Fatalf("wrong-platform diagnostic: %s", rejected)
	}

	g.store = filepath.Join(root, "build-store")
	write(t, context, "Shertfile", "FROM "+darwinRef+"\n")
	_, unpinned := g.shert(125, "build", "-t", "unpinned-darwin", context)
	if !strings.Contains(unpinned, "pull the Darwin base explicitly or pin it by digest") {
		t.Fatalf("unpinned base diagnostic: %s", unpinned)
	}
	pinned := registry + "/native@" + digest
	write(t, context, "Shertfile",
		"FROM "+pinned+" AS base\nFROM scratch\nCOPY --from=base /bin/hello /bin/hello\nCMD [\"/bin/hello\", \"say\"]\n")
	g.shert(0, "build", "-t", "pinned-darwin", context)
	built, _ := g.shert(0, "run", "--rm", "pinned-darwin")
	if strings.TrimSpace(built) != "hello from Darwin arm64" {
		t.Fatalf("unexpected native output %q", built)
	}

	g.store = filepath.Join(root, "compose-store")
	write(t, context, "compose.yaml", "services:\n  web:\n    image: "+pinned+"\n    network_mode: none\n")
	project := []string{"compose", "-f", filepath.Join(context, "compose.yaml"), "-p", "registry-gate"}
	g.shert(0, append(project, "up", "-d")...)
	defer g.shert(0, append(project, "down")...)
	g.shert(0, "wait", "registry-gate-web-1")
	logs, _ := g.shert(0, append(project, "logs")...)
	if !strings.Contains(logs, "hello from Darwin arm64") {
		t.Fatalf("unexpected Compose logs %q", logs)
	}
}
