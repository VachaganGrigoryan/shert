package composefile

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"github.com/compose-spec/compose-go/v2/cli"
	"github.com/compose-spec/compose-go/v2/loader"
	"github.com/compose-spec/compose-go/v2/types"
	"go.yaml.in/yaml/v4"
)

const protocol = 2

type request struct {
	Version   int
	Files     []string
	EnvFiles  []string `json:"env_files"`
	Profiles  []string
	Name      string
	Format    string
	Execution bool
}

type response struct {
	Version      int                    `json:"version"`
	Config       string                 `json:"config,omitempty"`
	Project      json.RawMessage        `json:"project,omitempty"`
	Healthchecks map[string]healthcheck `json:"healthchecks,omitempty"`
	Error        string                 `json:"error,omitempty"`
}

// Durations on the execution wire use integer nanoseconds, as in image config.
type healthcheck struct {
	Test          []string `json:"test,omitempty"`
	Timeout       *int64   `json:"timeout,omitempty"`
	Interval      *int64   `json:"interval,omitempty"`
	Retries       *uint64  `json:"retries,omitempty"`
	StartPeriod   *int64   `json:"start_period,omitempty"`
	StartInterval *int64   `json:"start_interval,omitempty"`
	Disable       bool     `json:"disable,omitempty"`
}

func Serve(in io.Reader, out io.Writer) error {
	var req request
	if err := json.NewDecoder(in).Decode(&req); err != nil {
		return err
	}
	resp, err := load(context.Background(), req)
	if err != nil {
		resp.Error = err.Error()
	}
	resp.Version = protocol
	return json.NewEncoder(out).Encode(resp)
}

func load(ctx context.Context, req request) (response, error) {
	if req.Version != protocol {
		return response{}, fmt.Errorf("incompatible Compose helper protocol %d", req.Version)
	}
	for i, f := range req.EnvFiles {
		abs, err := filepath.Abs(f)
		if err != nil {
			return response{}, err
		}
		req.EnvFiles[i] = abs
	}
	cwd, err := os.Getwd()
	if err != nil {
		return response{}, err
	}
	options := []cli.ProjectOptionsFn{cli.WithOsEnv}
	if _, set := os.LookupEnv("PWD"); !set {
		options = append(options, cli.WithEnv([]string{"PWD=" + cwd}))
	}
	options = append(options,
		cli.WithEnvFiles(req.EnvFiles...), cli.WithDotEnv,
		cli.WithConfigFileEnv, cli.WithDefaultConfigPath,
		cli.WithEnvFiles(req.EnvFiles...), cli.WithDotEnv,
		cli.WithName(req.Name), cli.WithDiscardEnvFile,
	)
	options = append(options, cli.WithDefaultProfiles(req.Profiles...))
	if req.Execution {
		options = append(options, cli.WithLoadOptions(func(opts *loader.Options) {
			opts.SkipInclude = true
			opts.SkipExtends = true
		}))
	}
	projectOptions, err := cli.NewProjectOptions(req.Files, options...)
	if err != nil {
		return response{}, err
	}
	for _, f := range projectOptions.ConfigPaths {
		if f == "-" {
			return response{}, fmt.Errorf("Compose configuration requires local files")
		}
	}
	if req.Execution {
		if err := validateFileFeatures(ctx, projectOptions); err != nil {
			return response{}, err
		}
	}
	project, err := projectOptions.LoadProject(ctx)
	if err != nil {
		return response{}, err
	}
	checks := map[string]healthcheck{}
	var rawServices map[string]any
	if req.Execution {
		// Normalization fills an omitted dockerfile with Dockerfile. Recover
		// presence from the merged, interpolated input before that default.
		rawOptions, err := cli.NewProjectOptions(req.Files, append(options[:len(options):len(options)], cli.WithNormalization(false))...)
		if err != nil {
			return response{}, err
		}
		model, err := rawOptions.LoadModel(ctx)
		if err != nil {
			return response{}, err
		}
		rawServices, _ = model["services"].(map[string]any)
	}
	for name, service := range project.Services {
		if service.Build != nil {
			for key, value := range service.Build.Args {
				if value == nil {
					if v, ok := project.Environment[key]; ok {
						service.Build.Args[key] = &v
					}
				}
			}
			if req.Execution {
				raw, _ := rawServices[name].(map[string]any)
				build, _ := raw["build"].(map[string]any)
				if value, explicit := build["dockerfile"]; !explicit || value == nil {
					service.Build.Dockerfile = ""
				} else if value == "" {
					return response{}, fmt.Errorf("service %s: explicit build.dockerfile is empty", name)
				}
			}
		}
		if req.Execution {
			service.Profiles = nil
			if check := service.HealthCheck; check != nil {
				checks[name] = healthcheck{
					Test: check.Test, Timeout: (*int64)(check.Timeout), Interval: (*int64)(check.Interval),
					Retries: check.Retries, StartPeriod: (*int64)(check.StartPeriod),
					StartInterval: (*int64)(check.StartInterval), Disable: check.Disable,
				}
				service.HealthCheck = nil
			}
		}
		project.Services[name] = service
	}
	if req.Execution {
		dropInactiveResources(project)
		data, err := project.MarshalJSON()
		return response{Project: data, Healthchecks: checks}, err
	}
	switch req.Format {
	case "json":
		data, err := project.MarshalJSON()
		if err != nil {
			return response{}, err
		}
		var formatted bytes.Buffer
		if err := json.Indent(&formatted, data, "", "  "); err != nil {
			return response{}, err
		}
		return response{Config: strings.ReplaceAll(formatted.String(), "$", "$$") + "\n"}, nil
	case "yaml":
		data, err := project.MarshalYAML()
		return response{Config: strings.ReplaceAll(string(data), "$", "$$")}, err
	default:
		return response{}, fmt.Errorf("unknown Compose config format %q", req.Format)
	}
}

func dropInactiveResources(project *types.Project) {
	references := func(services types.Services) (map[string]bool, map[string]bool) {
		networks, volumes := map[string]bool{}, map[string]bool{}
		for _, service := range services {
			for network := range service.Networks {
				networks[network] = true
			}
			for _, mount := range service.Volumes {
				if mount.Type == types.VolumeTypeVolume {
					volumes[mount.Source] = true
				}
			}
		}
		return networks, volumes
	}
	activeNetworks, activeVolumes := references(project.Services)
	inactiveNetworks, inactiveVolumes := references(project.DisabledServices)
	// M4 provisions declared resources even when no service uses them.
	// Prune only declarations referenced exclusively by inactive services.
	for network := range inactiveNetworks {
		if !activeNetworks[network] {
			delete(project.Networks, network)
		}
	}
	for volume := range inactiveVolumes {
		if !activeVolumes[volume] {
			delete(project.Volumes, volume)
		}
	}
}

func validateFileFeatures(ctx context.Context, options *cli.ProjectOptions) error {
	dir, err := options.GetWorkingDir()
	if err != nil {
		return err
	}
	details, err := options.ReadConfigFiles(ctx, dir, options)
	if err != nil {
		return err
	}
	for _, f := range details.ConfigFiles {
		var content map[string]any
		if err := yaml.Unmarshal(f.Content, &content); err != nil {
			return fmt.Errorf("%s: %w", f.Filename, err)
		}
		if _, found := content["include"]; found {
			return fmt.Errorf("%s: unsupported Compose field include", f.Filename)
		}
		services, _ := content["services"].(map[string]any)
		for name, raw := range services {
			service, _ := raw.(map[string]any)
			if _, found := service["extends"]; found {
				return fmt.Errorf("%s: service %s: unsupported Compose field extends", f.Filename, name)
			}
		}
	}
	return nil
}
