package composefile

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestExecutionProfileAndBuildDefaults(t *testing.T) {
	t.Setenv("COMPOSE_PROFILES", "tools")
	t.Setenv("BUILD_RECIPE", "Dockerfile")
	dir := t.TempDir()
	file := filepath.Join(dir, "compose.yaml")
	const config = `
services:
  auto:
    build: .
    healthcheck:
      test: test -f /ready
      interval: 200ms
      start_period: 0s
  explicit:
    build:
      context: .
      dockerfile: ${BUILD_RECIPE:-Dockerfile}
  debug:
    profiles: [tools]
    image: debug:v1
    volumes: [debug:/debug]
  admin:
    profiles: [admin]
    image: admin:v1
volumes:
  debug:
  declared:
`
	if err := os.WriteFile(file, []byte(config), 0600); err != nil {
		t.Fatal(err)
	}
	req := request{Version: protocol, Files: []string{file}, Execution: true, Format: "json"}
	for _, tc := range []struct {
		profiles []string
		present  string
		absent   string
		volume   bool
	}{
		{nil, "debug", "admin", true},
		{[]string{"admin"}, "admin", "debug", false},
	} {
		req.Profiles = tc.profiles
		got, err := load(context.Background(), req)
		if err != nil {
			t.Fatal(err)
		}
		var project struct {
			Services map[string]struct {
				Build struct {
					Dockerfile string
				}
				Profiles []string
			}
			Volumes map[string]json.RawMessage
		}
		if err := json.Unmarshal(got.Project, &project); err != nil {
			t.Fatal(err)
		}
		enabled, present := project.Services[tc.present]
		_, absent := project.Services[tc.absent]
		if !present || absent || len(enabled.Profiles) != 0 {
			t.Fatalf("unexpected active services: %s", got.Project)
		}
		if _, ok := project.Volumes["debug"]; ok != tc.volume {
			t.Fatalf("unexpected active volumes: %s", got.Project)
		}
		if _, ok := project.Volumes["declared"]; !ok {
			t.Fatalf("lost a declared volume from prior Compose behavior: %s", got.Project)
		}
		if project.Services["auto"].Build.Dockerfile != "" ||
			project.Services["explicit"].Build.Dockerfile != "Dockerfile" {
			t.Fatalf("lost explicit recipe selection: %s", got.Project)
		}
		check := got.Healthchecks["auto"]
		if check.Interval == nil || *check.Interval != 200000000 ||
			check.StartPeriod == nil || *check.StartPeriod != 0 ||
			len(check.Test) != 2 || check.Test[0] != "CMD-SHELL" {
			t.Fatalf("unexpected health check: %+v", check)
		}
	}
	req.Execution = false
	got, err := load(context.Background(), req)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(got.Config, `"dockerfile": "Dockerfile"`) ||
		!strings.Contains(got.Config, `"healthcheck"`) || len(got.Healthchecks) != 0 {
		t.Fatalf("unexpected normalized config: %s", got.Config)
	}
}
