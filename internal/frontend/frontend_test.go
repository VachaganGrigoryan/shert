package frontend

import (
	"bytes"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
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
	if result.Version != 1 {
		t.Fatalf("response version = %d, want 1", result.Version)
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
	req := request{Version: 1, Operation: "parse", Recipe: recipe}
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
		Version:   1,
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
		Version:   1,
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
		Version:   1,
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
		{"args", "ARG BASE\n" + from, "line 1: ARG is unsupported"},
		{"options", from + "RUN --mount=type=cache,target=/tmp true\n", "line 2: RUN options"},
		{"copy from", from + "COPY --from=old a /b\n", "line 2: COPY options"},
		{"heredoc", from + "RUN <<EOF\ntrue\nEOF\n", "line 2: RUN heredocs"},
		{"platform", "FROM --platform=linux/amd64 alpine\n", "line 1: FROM options"},
		{"scratch", "FROM scratch\n", "literal native image"},
		{"stage alias", "FROM alpine AS stage\n", "FROM aliases"},
		{"multiple stages", from + from, "exactly one FROM"},
		{"directive", "# syntax=docker/dockerfile:1\n" + from, "# syntax is unsupported"},
		{"invalid json arguments", from + "COPY [42, \"/b\"]\n", "line 2:"},
		{"empty run", from + "RUN []\n", "RUN requires a command"},
		{"empty shell cmd", from + "CMD\n", "CMD requires a command or JSON array"},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			result := invoke(t, request{Version: 1, Operation: "parse", Recipe: test.recipe})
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
		{`{"version":2,"operation":"parse"}`, "unsupported protocol version 2"},
		{`{"version":1,"operation":"other"}`, "unsupported operation"},
		{`{"version":1} {"version":1}`, "exactly one request"},
		{`{"version":1,`, "decode request"},
		{`{"version":1,"operation":"ignore","patterns":"["}`, "parse ignore patterns"},
	}
	for _, test := range tests {
		if result := invokeRaw(t, test.raw); !strings.Contains(result.Error, test.message) {
			t.Fatalf("request %q = %+v, want error containing %q", test.raw, result, test.message)
		}
	}
}
