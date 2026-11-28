package frontend

import (
	"bytes"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
	"time"
)

const nativeBase = "ghcr.io/freebsd/freebsd-notoolchain:15.1"

func invoke(t *testing.T, req request) response {
	t.Helper()
	input, err := json.Marshal(req)
	if err != nil {
		t.Fatal(err)
	}
	return invokeRaw(t, string(input))
}

func invokeRaw(t *testing.T, raw string) response {
	t.Helper()
	var out bytes.Buffer
	if err := Serve(strings.NewReader(raw), &out); err != nil {
		t.Fatal(err)
	}
	var result response
	if err := json.Unmarshal(out.Bytes(), &result); err != nil {
		t.Fatal(err)
	}
	if result.Version != protocolVersion {
		t.Fatalf("response version = %d, want %d", result.Version, protocolVersion)
	}
	return result
}

func TestParseAndResolve(t *testing.T) {
	recipe := "FROM " + nativeBase + "\n" + `ENV DIR="$ROOT/my work" SAME=updated PREVIOUS=$SAME
WORKDIR "$DIR"
WORKDIR child
COPY ["${SOURCE}", "./"]
RUN printf '%s  %s\n' "$SAME" "two words"
RUN ["/bin/echo", "${SOURCE}", "two words", ""]
CMD echo "$DIR"
CMD ["/bin/echo", "hello from FreeBSD"]
`
	req := request{Version: protocolVersion, Operation: "parse", Recipe: recipe}
	parsed := invoke(t, req)
	if parsed.Error != "" || parsed.Base != nativeBase || parsed.Instructions != nil {
		t.Fatalf("unexpected parse response: %+v", parsed)
	}
	req.Operation = "resolve"
	req.Env = []string{"ROOT=/usr/local", "SAME=base", "SOURCE=hello world.txt"}
	req.Workdir = "/tmp"
	resolved := invoke(t, req)
	if resolved.Error != "" || resolved.Base != nativeBase || resolved.Instructions == nil {
		t.Fatalf("unexpected resolve response: %+v", resolved)
	}
	want := []instruction{
		{Op: "ENV", Line: 2, Args: []string{"DIR=/usr/local/my work", "SAME=updated", "PREVIOUS=base"}},
		{Op: "WORKDIR", Line: 3, Args: []string{"/usr/local/my work"}},
		{Op: "WORKDIR", Line: 4, Args: []string{"/usr/local/my work/child"}},
		{Op: "COPY", Line: 5, Args: []string{"hello world.txt", "./"}},
		{Op: "RUN", Line: 6, Shell: true, Args: []string{`printf '%s  %s\n' "$SAME" "two words"`}},
		{Op: "RUN", Line: 7, Args: []string{"/bin/echo", "${SOURCE}", "two words", ""}},
		{Op: "CMD", Line: 8, Shell: true, Args: []string{`echo "$DIR"`}},
		{Op: "CMD", Line: 9, Args: []string{"/bin/echo", "hello from FreeBSD"}},
	}
	if !reflect.DeepEqual(*resolved.Instructions, want) {
		t.Fatalf("instructions = %#v, want %#v", *resolved.Instructions, want)
	}
}

func TestResolveRelativeBaseWorkdir(t *testing.T) {
	result := invoke(t, request{
		Version:   protocolVersion,
		Operation: "resolve",
		Recipe:    "FROM " + nativeBase + "\nWORKDIR nested\n",
		Workdir:   "/base",
	})
	if result.Error != "" || result.Instructions == nil || len(*result.Instructions) != 1 {
		t.Fatalf("unexpected resolve response: %+v", result)
	}
	if got := (*result.Instructions)[0].Args; !reflect.DeepEqual(got, []string{"/base/nested"}) {
		t.Fatalf("workdir arguments = %v, want [/base/nested]", got)
	}
}

func TestResolveEmptyCommand(t *testing.T) {
	result := invoke(t, request{
		Version:   protocolVersion,
		Operation: "resolve",
		Recipe:    "FROM " + nativeBase + "\nCMD []\n",
	})
	want := []instruction{{Op: "CMD", Line: 2, Args: []string{}}}
	if result.Error != "" || result.Instructions == nil || !reflect.DeepEqual(*result.Instructions, want) {
		t.Fatalf("unexpected resolve response: %+v, want %#v", result, want)
	}
}

func TestIgnoreNegationWithinExcludedParent(t *testing.T) {
	result := invoke(t, request{
		Version:   protocolVersion,
		Operation: "ignore",
		Patterns:  "# comment\n/drop/\n!drop/nested/keep.txt\n*.tmp\n",
		Paths:     []string{"drop", "drop/nested", "drop/nested/keep.txt", "drop/other.txt", "trash.tmp", "live.txt"},
	})
	want := []string{"drop/nested/keep.txt", "live.txt"}
	if result.Error != "" || result.Included == nil || !reflect.DeepEqual(*result.Included, want) {
		t.Fatalf("unexpected ignore response: %+v, want %v", result, want)
	}
}

func TestUnsupportedRecipes(t *testing.T) {
	from := "FROM " + nativeBase + "\n"
	tests := []struct {
		name, recipe, message string
	}{
		{"no stage", "# comment\n", "file with no instructions"},
		{"arg options", "ARG --flag=x BASE\n" + from, "line 1: ARG option"},
		{"undeclared from variable", "FROM ${MISSING}:15.1\n", "line 1: FROM uses undeclared build arguments: MISSING"},
		{"undeclared default", "ARG OTHER\nFROM ${MISSING:-alpine}\n", "line 2: FROM uses undeclared build arguments: MISSING"},
		{"unset from variable", "ARG BASE\nFROM $BASE\n", "line 2: FROM base name ($BASE) should not be blank"},
		{"blank base", "ARG BASE=\nFROM ${BASE}\n", "line 2: FROM base name (${BASE}) should not be blank"},
		{"options", from + "RUN --network=host true\n", "line 2: RUN option"},
		{"heredoc", from + "RUN <<EOF\ntrue\nEOF\n", "line 2: RUN heredocs"},
		{"platform", "FROM --platform=linux/amd64 alpine\n", "line 1: FROM --platform"},
		{"directive", "# syntax=docker/dockerfile:1\n" + from, "# syntax is unsupported"},
		{"invalid json arguments", from + "COPY [42, \"/b\"]\n", "line 2:"},
		{"empty run", from + "RUN []\n", "RUN requires a command"},
		{"empty shell cmd", from + "CMD\n", "CMD requires a command or JSON array"},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			result := invoke(t, request{Version: protocolVersion, Operation: "parse", Recipe: test.recipe})
			if !strings.Contains(result.Error, test.message) || result.Base != "" || result.Instructions != nil {
				t.Fatalf("response = %+v, want error containing %q", result, test.message)
			}
		})
	}
}

func TestInvalidRequests(t *testing.T) {
	tests := []struct {
		raw, message string
	}{
		{`{"version":1,"operation":"parse"}`, "unsupported protocol version 1"},
		{`{"version":3,"operation":"parse"}`, "unsupported protocol version 3"},
		{`{"version":4,"operation":"other"}`, "unsupported operation"},
		{`{"version":4} {"version":4}`, "exactly one request"},
		{`{"version":4,`, "decode request"},
		{`{"version":4,"operation":"ignore","patterns":"["}`, "parse ignore patterns"},
	}
	for _, test := range tests {
		if result := invokeRaw(t, test.raw); !strings.Contains(result.Error, test.message) {
			t.Fatalf("request %q = %+v, want error containing %q", test.raw, result, test.message)
		}
	}
}

func TestCopyFlagsShellAndHealth(t *testing.T) {
	result := invoke(t, request{Version: protocolVersion, Operation: "resolve", Recipe: `FROM scratch
ARG PERMISSIONS=0000
COPY --chmod=$PERMISSIONS --chown=123:456 source /target
COPY --chmod=u=rwX,go=rX --chown=42 tree /tree
SHELL ["/bin/sh", "-ec"]
HEALTHCHECK --interval=2s --timeout=1s --start-period=3s --start-interval=500ms --retries=2 CMD echo alive
HEALTHCHECK CMD ["/bin/check", "valid"]
HEALTHCHECK NONE
`})
	if result.Error != "" || result.Instructions == nil || len(*result.Instructions) != 6 {
		t.Fatalf("response = %+v", result)
	}
	steps := *result.Instructions
	if mode, owner := steps[0].Mode, steps[0].Owner; mode == nil || *mode != 0 ||
		owner == nil || *owner != (copyOwner{UID: 123, GID: 456}) {
		t.Fatalf("unexpected octal COPY: %+v", steps[0])
	}
	if owner := steps[1].Owner; steps[1].SymbolicMode != "u=rwX,go=rX" ||
		owner == nil || *owner != (copyOwner{UID: 42, GID: 42}) {
		t.Fatalf("unexpected symbolic COPY: %+v", steps[1])
	}
	if got := steps[2].Args; !reflect.DeepEqual(got, []string{"/bin/sh", "-ec"}) {
		t.Fatalf("shell = %q", got)
	}
	health := steps[3].Health
	if health == nil || !reflect.DeepEqual(health.Test, []string{"CMD-SHELL", "echo alive"}) ||
		health.Interval != 2*time.Second || health.Timeout != time.Second ||
		health.StartPeriod != 3*time.Second || health.StartInterval != 500*time.Millisecond || health.Retries != 2 {
		t.Fatalf("shell health check = %+v", health)
	}
	if health := steps[4].Health; health == nil || !reflect.DeepEqual(health.Test, []string{"CMD", "/bin/check", "valid"}) {
		t.Fatalf("exec health check = %+v", health)
	}
	if health := steps[5].Health; health == nil || !reflect.DeepEqual(health.Test, []string{"NONE"}) {
		t.Fatalf("health check reset = %+v", health)
	}

	result = invoke(t, request{Version: protocolVersion, Operation: "modes",
		SymbolicMode: "u+s,u=rwX,go=rX", InputModes: []uint16{0o600, 0o700, 0o10600}})
	if want := (map[uint16]uint16{0o600: 0o644, 0o700: 0o755, 0o10600: 0o755}); !reflect.DeepEqual(result.Modes, want) {
		t.Fatalf("resolved modes = %v, want %v", result.Modes, want)
	}
}

func TestInvalidCopyFlagsAndHealth(t *testing.T) {
	for _, step := range []string{
		"COPY --chmod=10000 input /output",
		"COPY --chmod=889 input /output",
		"COPY --chmod=${UNSET} input /output",
		"COPY --chown=root input /output",
		"COPY --chown=1:4294967295 input /output",
		"COPY --chown=1: input /output",
		"HEALTHCHECK --interval=1s NONE",
		"SHELL /bin/sh -c",
	} {
		result := invoke(t, request{Version: protocolVersion, Operation: "resolve", Recipe: "FROM scratch\n" + step + "\n"})
		if result.Error == "" {
			t.Errorf("expected an error for %q", step)
		}
	}
}

func TestMetaArgs(t *testing.T) {
	tests := []struct {
		name, recipe string
		buildArgs    map[string]string
		base         string
		unused       []string
	}{
		{"default", "ARG TAG=15.1\nFROM ghcr.io/freebsd/freebsd-notoolchain:${TAG}\n", nil, nativeBase, nil},
		{"override wins", "ARG BASE=alpine:3.24.4\nFROM $BASE\n", map[string]string{"BASE": nativeBase}, nativeBase, nil},
		{"empty override wins", "ARG SUFFIX=-bad\nFROM " + nativeBase + "${SUFFIX}\n", map[string]string{"SUFFIX": ""}, nativeBase, nil},
		{"override without default", "ARG BASE\nFROM $BASE\n", map[string]string{"BASE": nativeBase}, nativeBase, nil},
		{"declared unset uses default", "ARG TAG\nFROM ghcr.io/freebsd/freebsd-notoolchain:${TAG:-15.1}\n", nil, nativeBase, nil},
		{"chained defaults", "ARG A=ghcr.io/freebsd/freebsd-notoolchain\nARG B=${A}:15.1\nFROM $B\n", nil, nativeBase, nil},
		{"chained override", "ARG A=wrong\nARG B=${A}:15.1\nFROM $B\n", map[string]string{"A": "ghcr.io/freebsd/freebsd-notoolchain"}, nativeBase, nil},
		{"unused build args", "ARG USED=15.1\nFROM ghcr.io/freebsd/freebsd-notoolchain:$USED\n", map[string]string{"USED": "15.1", "ZED": "1", "ALPHA": ""}, nativeBase, []string{"ALPHA", "ZED"}},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			for _, operation := range []string{"parse", "resolve"} {
				result := invoke(t, request{Version: protocolVersion, Operation: operation, Recipe: test.recipe, BuildArgs: test.buildArgs})
				if result.Error != "" || result.Base != test.base || !reflect.DeepEqual(result.Unused, test.unused) {
					t.Fatalf("%s response = %+v, want base %q unused %v", operation, result, test.base, test.unused)
				}
			}
		})
	}
}

func TestMetaArgsAbsentFromResolvedEnv(t *testing.T) {
	result := invoke(t, request{
		Version:   protocolVersion,
		Operation: "resolve",
		Recipe:    "ARG META=default\nFROM " + nativeBase + "\nENV SEEN=\"[${META}]\"\nWORKDIR /$META\n",
		BuildArgs: map[string]string{"META": "override"},
		Env:       []string{"BASE=1"},
	})
	want := []instruction{
		{Op: "ENV", Line: 3, Args: []string{"SEEN=[]"}},
		{Op: "WORKDIR", Line: 4, Args: []string{"/"}},
	}
	if result.Error != "" || result.Instructions == nil || !reflect.DeepEqual(*result.Instructions, want) {
		t.Fatalf("unexpected resolve response: %+v, want %#v", result, want)
	}
}

func TestStageArgumentsAndDependencies(t *testing.T) {
	recipe := "ARG GLOBAL=global\n" +
		"FROM --platform=$TARGETPLATFORM " + nativeBase + " AS builder\n" +
		"ARG GLOBAL\nARG LOCAL=$GLOBAL\nENV GLOBAL=image\nRUN echo $LOCAL\n" +
		"FROM builder AS inherited\nRUN echo $LOCAL\n" +
		"FROM scratch AS selected\nCOPY --from=0 /payload /payload\n" +
		"RUN --mount=type=bind,from=builder,target=/temp true\n"
	req := request{Version: protocolVersion, Operation: "resolve", Recipe: recipe, Platform: "freebsd/arm64"}
	parsed := invoke(t, req)
	if parsed.Error != "" || len(parsed.Stages) != 3 || !reflect.DeepEqual(parsed.Stages[2].Dependencies, []string{"0", "builder"}) {
		t.Fatalf("unexpected stage graph: %+v", parsed)
	}
	want := map[string]string{"LOCAL": "global", "GLOBAL": "global"}
	if !reflect.DeepEqual(parsed.StageArgs, want) || !reflect.DeepEqual((*parsed.Instructions)[1].RunArgs, want) {
		t.Fatalf("unexpected stage arguments: %+v", parsed)
	}
	req.Stage, req.InheritedArgs = 1, parsed.StageArgs
	inherited := invoke(t, req)
	if inherited.Error != "" || !reflect.DeepEqual((*inherited.Instructions)[0].RunArgs, want) {
		t.Fatalf("unexpected inheritance: %+v", inherited)
	}
	req.Stage, req.InheritedArgs = 2, nil
	selected := invoke(t, req)
	if selected.Error != "" || len(selected.StageArgs) != 0 || selected.Base != "scratch" ||
		(*selected.Instructions)[1].Mounts[0].From != "builder" {
		t.Fatalf("unexpected isolated stage: %+v", selected)
	}
}

func TestStageErrors(t *testing.T) {
	for _, test := range []struct{ recipe, message string }{
		{"FROM scratch\nCOPY --from=missing /x /x\nFROM scratch AS missing\n", "must precede"},
		{"FROM scratch AS x\nFROM scratch AS x\n", "duplicate"},
		{"FROM --platform=freebsd/amd64 scratch\n", "expected native platform"},
		{"FROM scratch\nRUN --mount=type=secret,target=/data true\n", "mount type \"secret\" is unsupported"},
		{"FROM scratch\nRUN --mount=target=/data,rw true\n", "read-only sources"},
	} {
		out := invoke(t, request{Version: protocolVersion, Operation: "resolve", Platform: "freebsd/arm64", Recipe: test.recipe})
		if !strings.Contains(out.Error, test.message) {
			t.Fatalf("%q: got %q, want %q", test.recipe, out.Error, test.message)
		}
	}
}

func TestResolveTmpfsAndLockedCacheMounts(t *testing.T) {
	out := invoke(t, request{Version: protocolVersion, Operation: "resolve",
		Recipe: "FROM scratch\nRUN --mount=type=tmpfs,target=/scratch,size=64k " +
			"--mount=type=cache,id=pkg,sharing=locked,target=/pkg true\n"})
	if out.Error != "" || out.Instructions == nil || len(*out.Instructions) != 1 {
		t.Fatalf("unexpected response: %+v", out)
	}
	want := []mount{{Type: "tmpfs", Target: "/scratch", Size: 65536}, {Type: "cache", Target: "/pkg", CacheID: "pkg"}}
	if got := (*out.Instructions)[0].Mounts; !reflect.DeepEqual(got, want) {
		t.Fatalf("mounts = %+v, want %+v", got, want)
	}
}
