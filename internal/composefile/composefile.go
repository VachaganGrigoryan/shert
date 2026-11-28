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
	"go.yaml.in/yaml/v4"
)

const protocol = 1

type request struct {
	Version   int
	Files     []string
	EnvFiles  []string `json:"env_files"`
	Name      string
	Format    string
	Execution bool
}

type response struct {
	Version int             `json:"version"`
	Config  string          `json:"config,omitempty"`
	Project json.RawMessage `json:"project,omitempty"`
	Error   string          `json:"error,omitempty"`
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
	if req.Execution {
		options = append(options, cli.WithDefaultProfiles("*"), cli.WithLoadOptions(func(opts *loader.Options) {
			opts.SkipInclude = true
			opts.SkipExtends = true
		}))
	} else {
		options = append(options, cli.WithDefaultProfiles())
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
	for name, service := range project.Services {
		if service.Build != nil {
			for key, value := range service.Build.Args {
				if value == nil {
					if v, ok := project.Environment[key]; ok {
						service.Build.Args[key] = &v
					}
				}
			}
		}
		project.Services[name] = service
	}
	if req.Execution {
		data, err := project.MarshalJSON()
		return response{Project: data}, err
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
			for _, key := range []string{"extends", "profiles"} {
				if _, found := service[key]; found {
					return fmt.Errorf("%s: service %s: unsupported Compose field %s", f.Filename, name, key)
				}
			}
		}
	}
	return nil
}
