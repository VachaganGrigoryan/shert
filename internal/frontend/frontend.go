package frontend

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path"
	"sort"
	"strconv"
	"strings"

	"github.com/moby/buildkit/frontend/dockerfile/instructions"
	"github.com/moby/buildkit/frontend/dockerfile/linter"
	"github.com/moby/buildkit/frontend/dockerfile/parser"
	"github.com/moby/buildkit/frontend/dockerfile/shell"
	dockerspec "github.com/moby/docker-image-spec/specs-go/v1"
	"github.com/moby/patternmatcher"
	"github.com/moby/patternmatcher/ignorefile"
	mode "github.com/tonistiigi/dchapes-mode"
)

const protocolVersion = 4

type request struct {
	Version       int               `json:"version"`
	Operation     string            `json:"operation"`
	Recipe        string            `json:"recipe"`
	Env           []string          `json:"env"`
	Workdir       string            `json:"workdir"`
	Patterns      string            `json:"patterns"`
	Paths         []string          `json:"paths"`
	BuildArgs     map[string]string `json:"build_args"`
	Platform      string            `json:"platform"`
	Stage         int               `json:"stage"`
	InheritedArgs map[string]string `json:"inherited_args"`
	SymbolicMode  string            `json:"symbolic_mode"`
	InputModes    []uint16          `json:"input_modes"`
}

type response struct {
	Version      int               `json:"version"`
	Stages       []stageInfo       `json:"stages,omitempty"`
	StageArgs    map[string]string `json:"stage_args,omitempty"`
	Base         string            `json:"base,omitempty"`
	Instructions *[]instruction    `json:"instructions,omitempty"`
	Included     *[]string         `json:"included,omitempty"`
	Unused       []string          `json:"unused_build_args,omitempty"`
	Modes        map[uint16]uint16 `json:"modes,omitempty"`
	Error        string            `json:"error,omitempty"`
}

type instruction struct {
	Op           string                        `json:"op"`
	Line         int                           `json:"line"`
	Args         []string                      `json:"args"`
	Shell        bool                          `json:"shell,omitempty"`
	From         string                        `json:"from,omitempty"`
	RunArgs      map[string]string             `json:"run_args,omitempty"`
	Mounts       []mount                       `json:"mounts,omitempty"`
	Mode         *uint16                       `json:"mode,omitempty"`
	SymbolicMode string                        `json:"symbolic_mode,omitempty"`
	Owner        *copyOwner                    `json:"owner,omitempty"`
	Health       *dockerspec.HealthcheckConfig `json:"health,omitempty"`
}

type copyOwner struct {
	UID uint32 `json:"uid"`
	GID uint32 `json:"gid"`
}

type stageInfo struct {
	Name         string   `json:"name"`
	Base         string   `json:"base"`
	Line         int      `json:"line"`
	Dependencies []string `json:"dependencies,omitempty"`
}

type mount struct {
	Type    string `json:"type"`
	From    string `json:"from,omitempty"`
	Source  string `json:"source,omitempty"`
	Target  string `json:"target"`
	CacheID string `json:"id,omitempty"`
	Size    int64  `json:"size,omitempty"`
}

// Serve handles one request without accessing the build context or the host environment.
func Serve(input io.Reader, output io.Writer) error {
	result, err := handleRequest(input)
	result.Version = protocolVersion
	if err != nil {
		result = response{Version: protocolVersion, Error: err.Error()}
	}
	return json.NewEncoder(output).Encode(result)
}

func handleRequest(input io.Reader) (response, error) {
	decoder := json.NewDecoder(input)
	var req request
	if err := decoder.Decode(&req); err != nil {
		return response{}, fmt.Errorf("decode request: %w", err)
	}
	var trailing json.RawMessage
	if err := decoder.Decode(&trailing); err != io.EOF {
		return response{}, errors.New("expected exactly one request")
	}
	if req.Version != protocolVersion {
		return response{}, fmt.Errorf("unsupported protocol version %d", req.Version)
	}

	switch req.Operation {
	case "parse", "resolve":
		stages, info, globals, unused, err := parseRecipe(req.Recipe, req.Platform, req.BuildArgs)
		if err != nil {
			return response{}, err
		}
		if req.Stage < 0 || req.Stage >= len(stages) {
			return response{}, fmt.Errorf("no Dockerfile stage %d", req.Stage)
		}
		result := response{Base: info[req.Stage].Base, Stages: info, Unused: unused}
		if req.Operation == "resolve" {
			resolved, args, err := resolveInstructions(stages[req.Stage], req, globals)
			if err != nil {
				return response{}, err
			}
			result.Instructions, result.StageArgs = &resolved, args
		}
		return result, nil
	case "ignore":
		included, err := filterPaths(req.Patterns, req.Paths)
		return response{Included: &included}, err
	case "modes":
		resolved, err := resolveModes(req.SymbolicMode, req.InputModes)
		return response{Modes: resolved}, err
	default:
		return response{}, fmt.Errorf("unsupported operation %q", req.Operation)
	}
}

func parseRecipe(recipe, platform string, buildArgs map[string]string) ([]instructions.Stage, []stageInfo, map[string]string, []string, error) {
	stages, meta, err := parseInstructions(recipe)
	if err != nil {
		return nil, nil, nil, nil, err
	}
	globals := map[string]string{}
	declared := map[string]bool{}
	stageArguments := map[string]bool{}
	if os, arch, ok := strings.Cut(platform, "/"); ok {
		for _, prefix := range []string{"BUILD", "TARGET"} {
			for suffix, value := range map[string]string{"PLATFORM": platform, "OS": os, "ARCH": arch, "VARIANT": ""} {
				globals[prefix+suffix] = value
				declared[prefix+suffix] = true
			}
		}
	}
	lexer := shell.NewLex('\\')
	for _, command := range meta {
		for _, arg := range command.Args {
			declared[arg.Key] = true
			err := assignArgument(globals, globals, buildArgs, nil, arg, lexer)
			if err != nil {
				return nil, nil, nil, nil, fmt.Errorf("line %d: ARG: %w", command.Location()[0].Start.Line, err)
			}
		}
	}

	info := make([]stageInfo, len(stages))
	names := make(map[string]int)
	for index, stage := range stages {
		line := stage.Location[0].Start.Line
		if stage.Name != "" {
			if _, exists := names[stage.Name]; exists || stage.Name == "scratch" {
				return nil, nil, nil, nil, fmt.Errorf("line %d: duplicate or reserved stage name %q", line, stage.Name)
			}
			names[stage.Name] = index
		}
		base, err := expandFrom(lexer, stage.BaseName, globals, declared)
		if err != nil {
			return nil, nil, nil, nil, fmt.Errorf("line %d: %w", line, err)
		}
		if base == "" {
			return nil, nil, nil, nil, fmt.Errorf("line %d: FROM base name (%s) should not be blank", line, stage.BaseName)
		}
		if stage.Platform != "" {
			requested, err := expandFrom(lexer, stage.Platform, globals, declared)
			if err != nil {
				return nil, nil, nil, nil, fmt.Errorf("line %d: FROM --platform: %w", line, err)
			}
			if platform == "" || platform != requested {
				return nil, nil, nil, nil, fmt.Errorf("line %d: FROM --platform %q is unsupported; expected native platform %q", line, requested, platform)
			}
		}
		info[index] = stageInfo{Name: stage.Name, Base: base, Line: line}
		for _, cmd := range stage.Commands {
			line := cmd.Location()[0].Start.Line
			switch typed := cmd.(type) {
			case *instructions.RunCommand:
				if len(typed.CmdLine) == 0 || typed.CmdLine[0] == "" {
					return nil, nil, nil, nil, fmt.Errorf("line %d: RUN requires a command", line)
				}
				for _, mount := range instructions.GetMounts(typed) {
					if mount.From != "" {
						info[index].Dependencies = append(info[index].Dependencies, mount.From)
					}
				}
			case *instructions.CmdCommand:
				if typed.PrependShell && len(typed.CmdLine) == 0 {
					return nil, nil, nil, nil, fmt.Errorf("line %d: CMD requires a command or JSON array", line)
				}
			case *instructions.CopyCommand:
				if typed.From != "" {
					if strings.ContainsRune(typed.From, '$') {
						return nil, nil, nil, nil, fmt.Errorf("line %d: COPY --from does not support variable expansion", line)
					}
					info[index].Dependencies = append(info[index].Dependencies, typed.From)
				}
			case *instructions.ArgCommand:
				for _, arg := range typed.Args {
					stageArguments[arg.Key] = true
				}
			}
		}
	}
	for index, stage := range info {
		for _, dependency := range stage.Dependencies {
			if byIndex, err := strconv.Atoi(dependency); err == nil && (byIndex < 0 || byIndex >= index) {
				return nil, nil, nil, nil, fmt.Errorf("line %d: source stage index %s must precede its use", stage.Line, dependency)
			}
			if byName, exists := names[strings.ToLower(dependency)]; exists && byName >= index {
				return nil, nil, nil, nil, fmt.Errorf("line %d: source stage %q must precede its use", stage.Line, dependency)
			}
		}
	}
	var unused []string
	for key := range buildArgs {
		if !declared[key] && !stageArguments[key] {
			unused = append(unused, key)
		}
	}
	sort.Strings(unused)
	return stages, info, globals, unused, nil
}

func parseInstructions(recipe string) ([]instructions.Stage, []instructions.ArgCommand, error) {
	data := []byte(recipe)
	if _, _, location, ok := parser.DetectSyntax(data); ok {
		return nil, nil, fmt.Errorf("line %d: # syntax is unsupported", max(1, location[0].Start.Line))
	}
	for _, key := range []string{"escape", "check"} {
		if _, _, location, ok := parser.ParseDirective(key, data); ok {
			return nil, nil, fmt.Errorf("line %d: # %s is unsupported", location[0].Start.Line, key)
		}
	}
	parsed, err := parser.Parse(strings.NewReader(recipe))
	if err != nil {
		return nil, nil, located(err)
	}
	for _, node := range parsed.AST.Children {
		op := strings.ToUpper(node.Value)
		var acceptedFlags []string
		switch op {
		case "FROM":
			acceptedFlags = []string{"--platform="}
		case "COPY":
			acceptedFlags = []string{"--from=", "--chmod=", "--chown="}
		case "RUN":
			acceptedFlags = []string{"--mount="}
		case "HEALTHCHECK":
			if node.Next != nil && !strings.EqualFold(node.Next.Value, "NONE") {
				acceptedFlags = []string{"--interval=", "--timeout=", "--start-period=", "--start-interval=", "--retries="}
			}
		case "ARG", "WORKDIR", "ENV", "CMD", "ENTRYPOINT", "USER", "EXPOSE", "LABEL", "SHELL":
		default:
			return nil, nil, fmt.Errorf("line %d: %s is unsupported", node.StartLine, op)
		}
		for _, flag := range node.Flags {
			accepted := false
			for _, prefix := range acceptedFlags {
				if value, ok := strings.CutPrefix(flag, prefix); ok && value != "" {
					accepted = true
					break
				}
			}
			if !accepted {
				return nil, nil, fmt.Errorf("line %d: %s option %q is unsupported", node.StartLine, op, flag)
			}
		}
		if len(node.Heredocs) > 0 {
			return nil, nil, fmt.Errorf("line %d: %s heredocs are unsupported", node.StartLine, op)
		}
	}
	stages, meta, err := instructions.Parse(parsed.AST, linter.New(&linter.Config{SkipAll: true}))
	if err != nil {
		return nil, nil, located(err)
	}
	if len(stages) == 0 {
		return nil, nil, errors.New("a build needs at least one FROM stage")
	}
	return stages, meta, nil
}

func located(err error) error {
	var location *parser.LocationError
	if errors.As(err, &location) && len(location.Locations) > 0 && len(location.Locations[0]) > 0 {
		return fmt.Errorf("line %d: %w", max(1, location.Locations[0][0].Start.Line), err)
	}
	return err
}

func expandFrom(lexer *shell.Lex, expression string, globals map[string]string, declared map[string]bool) (string, error) {
	match, err := lexer.ProcessWordWithMatches(expression, shell.EnvsFromSlice(assignments(globals)))
	if err != nil {
		return "", err
	}
	var undeclared []string
	for name := range match.Unmatched {
		if !declared[name] {
			undeclared = append(undeclared, name)
		}
	}
	if len(undeclared) > 0 {
		sort.Strings(undeclared)
		return "", fmt.Errorf("FROM uses undeclared build arguments: %s", strings.Join(undeclared, ", "))
	}
	return match.Result, nil
}

func assignments(vars map[string]string) []string {
	values := make([]string, 0, len(vars))
	for name, value := range vars {
		values = append(values, name+"="+value)
	}
	sort.Strings(values)
	return values
}

func assignArgument(into, fallback, overrides map[string]string, env []string, arg instructions.KeyValuePairOptional, lexer *shell.Lex) error {
	value, ok := overrides[arg.Key]
	if !ok && arg.Value != nil {
		var err error
		value, _, err = lexer.ProcessWord(*arg.Value, shell.EnvsFromSlice(append(assignments(into), env...)))
		if err != nil {
			return err
		}
		ok = true
	}
	if !ok {
		value, ok = into[arg.Key]
	}
	if !ok {
		value, ok = fallback[arg.Key]
	}
	if ok {
		if strings.ContainsRune(value, 0) {
			return errors.New("build argument contains a NUL byte")
		}
		into[arg.Key] = value
	}
	return nil
}

func resolveInstructions(stage instructions.Stage, req request, globals map[string]string) ([]instruction, map[string]string, error) {
	workdir := req.Workdir
	if workdir == "" {
		workdir = "/"
	}
	if !path.IsAbs(workdir) {
		return nil, nil, errors.New("base image working directory must be absolute")
	}
	env := append([]string(nil), req.Env...)
	args := make(map[string]string)
	for key, value := range req.InheritedArgs {
		args[key] = value
	}
	lexer := shell.NewLex('\\')
	result := make([]instruction, 0, len(stage.Commands))
	for _, cmd := range stage.Commands {
		step := instruction{Op: strings.ToUpper(cmd.Name()), Line: cmd.Location()[0].Start.Line}
		if typed, ok := cmd.(*instructions.ArgCommand); ok {
			for _, arg := range typed.Args {
				err := assignArgument(args, globals, req.BuildArgs, env, arg, lexer)
				if err != nil {
					return nil, nil, fmt.Errorf("line %d: ARG: %w", step.Line, err)
				}
			}
			continue
		}
		currentEnv := shell.EnvsFromSlice(append(assignments(args), env...))
		expand := func(word string) (string, error) {
			expanded, _, err := lexer.ProcessWord(word, currentEnv)
			return expanded, err
		}
		hadMode, hadOwner := false, false
		if copy, ok := cmd.(*instructions.CopyCommand); ok {
			hadMode, hadOwner = copy.Chmod != "", copy.Chown != ""
		}
		if expandable, ok := cmd.(instructions.SupportsSingleWordExpansion); ok {
			if err := expandable.Expand(expand); err != nil {
				return nil, nil, fmt.Errorf("line %d: %s: %w", step.Line, step.Op, err)
			}
		}
		switch typed := cmd.(type) {
		case *instructions.RunCommand:
			step.Args, step.Shell = typed.CmdLine, typed.PrependShell
			if len(args) > 0 {
				step.RunArgs = make(map[string]string, len(args))
				for key, value := range args {
					step.RunArgs[key] = value
				}
			}
			for _, spec := range instructions.GetMounts(typed) {
				converted, err := resolveMount(spec)
				if err != nil {
					return nil, nil, fmt.Errorf("line %d: RUN --mount: %w", step.Line, err)
				}
				step.Mounts = append(step.Mounts, converted)
			}
		case *instructions.CmdCommand:
			step.Args, step.Shell = typed.CmdLine, typed.PrependShell
		case *instructions.EntrypointCommand:
			step.Args, step.Shell = typed.CmdLine, typed.PrependShell
		case *instructions.CopyCommand:
			step.Args, step.From = append(typed.SourcePaths, typed.DestPath), typed.From
			if hadMode {
				if bits, err := strconv.ParseUint(typed.Chmod, 8, 12); err == nil {
					permission := uint16(bits)
					step.Mode = &permission
				} else if _, err := mode.ParseWithUmask(typed.Chmod, 0); err != nil {
					return nil, nil, fmt.Errorf("line %d: invalid COPY --chmod %q: %w", step.Line, typed.Chmod, err)
				} else {
					step.SymbolicMode = typed.Chmod
				}
			}
			if hadOwner {
				owner, err := parseCopyOwner(typed.Chown)
				if err != nil {
					return nil, nil, fmt.Errorf("line %d: COPY --chown: %w", step.Line, err)
				}
				step.Owner = &owner
			}
		case *instructions.ShellCommand:
			step.Args = typed.Shell
		case *instructions.HealthCheckCommand:
			step.Health = typed.Health
			for _, argument := range step.Health.Test {
				if strings.ContainsRune(argument, 0) {
					return nil, nil, fmt.Errorf("line %d: HEALTHCHECK argument contains a NUL byte", step.Line)
				}
			}
		case *instructions.UserCommand:
			step.Args = []string{typed.User}
		case *instructions.ExposeCommand:
			for _, port := range typed.Ports {
				expanded, err := expand(port)
				if err != nil {
					return nil, nil, fmt.Errorf("line %d: EXPOSE: %w", step.Line, err)
				}
				step.Args = append(step.Args, strings.Fields(expanded)...)
			}
		case *instructions.LabelCommand:
			for _, pair := range typed.Labels {
				step.Args = append(step.Args, pair.String())
			}
		case *instructions.WorkdirCommand:
			if typed.Path == "" {
				return nil, nil, fmt.Errorf("line %d: WORKDIR requires a nonempty path", step.Line)
			}
			if path.IsAbs(typed.Path) {
				workdir = path.Clean(typed.Path)
			} else {
				workdir = path.Join(workdir, typed.Path)
			}
			step.Args = []string{workdir}
		case *instructions.EnvCommand:
			for _, pair := range typed.Env {
				if pair.Key == "" || strings.Contains(pair.Key, "=") {
					return nil, nil, fmt.Errorf("line %d: invalid ENV name %q", step.Line, pair.Key)
				}
				step.Args = append(step.Args, pair.String())
			}
			env = append(env, step.Args...)
		}
		if step.Args == nil {
			step.Args = []string{}
		}
		for _, arg := range step.Args {
			if strings.ContainsRune(arg, 0) {
				return nil, nil, fmt.Errorf("line %d: %s argument contains a NUL byte", step.Line, step.Op)
			}
		}
		result = append(result, step)
	}
	return result, args, nil
}

func parseCopyOwner(text string) (copyOwner, error) {
	parse := func(id string) (uint32, error) {
		value, err := strconv.ParseUint(id, 10, 32)
		if err != nil || value == uint64(^uint32(0)) {
			return 0, fmt.Errorf("expected a numeric UID or GID, got %q", id)
		}
		return uint32(value), nil
	}
	uidText, gidText, pair := strings.Cut(text, ":")
	uid, err := parse(uidText)
	if err != nil {
		return copyOwner{}, err
	}
	gid := uid
	if pair {
		gid, err = parse(gidText)
	}
	return copyOwner{UID: uid, GID: gid}, err
}

// The helper receives only unique Unix permission bits with bit 12 indicating
// directory type. This preserves the symbolic X rule without any path access.
func resolveModes(expression string, inputs []uint16) (map[uint16]uint16, error) {
	set, err := mode.ParseWithUmask(expression, 0)
	if err != nil {
		return nil, err
	}
	result := make(map[uint16]uint16, len(inputs))
	for _, input := range inputs {
		if input > 0o17777 {
			return nil, fmt.Errorf("invalid COPY source mode: %#o", input)
		}
		value := os.FileMode(input & 0o777)
		for _, flag := range []struct {
			bit  uint16
			mode os.FileMode
		}{
			{0o4000, os.ModeSetuid}, {0o2000, os.ModeSetgid},
			{0o1000, os.ModeSticky}, {0o10000, os.ModeDir},
		} {
			if input&flag.bit != 0 {
				value |= flag.mode
			}
		}
		value = set.Apply(value)
		bits := uint16(value.Perm())
		if value&os.ModeSetuid != 0 {
			bits |= 0o4000
		}
		if value&os.ModeSetgid != 0 {
			bits |= 0o2000
		}
		if value&os.ModeSticky != 0 {
			bits |= 0o1000
		}
		result[input] = bits
	}
	return result, nil
}

func resolveMount(spec *instructions.Mount) (mount, error) {
	out := mount{Type: string(spec.Type), From: spec.From, Source: spec.Source, Target: spec.Target, CacheID: spec.CacheID, Size: spec.SizeLimit}
	if !path.IsAbs(spec.Target) || path.Clean(spec.Target) == "/" {
		return mount{}, errors.New("mount target must be an absolute path below /")
	}
	if spec.Mode != nil || spec.UID != nil || spec.GID != nil || spec.Env != nil {
		return mount{}, errors.New("mount mode, uid, gid and env overrides are unsupported")
	}
	switch spec.Type {
	case instructions.MountTypeBind:
		if !spec.ReadOnly || spec.CacheID != "" || spec.CacheSharing != "" {
			return mount{}, errors.New("bind mounts support read-only sources")
		}
	case instructions.MountTypeTmpfs:
		if spec.From != "" || spec.Source != "" || spec.ReadOnly || spec.CacheID != "" || spec.CacheSharing != "" || spec.SizeLimit < 0 {
			return mount{}, errors.New("tmpfs supports only target and size")
		}
	case instructions.MountTypeCache:
		if spec.From != "" || spec.Source != "" || spec.ReadOnly || (spec.CacheSharing != "" && spec.CacheSharing != instructions.MountSharingLocked) {
			return mount{}, errors.New("cache mounts support writable store-owned directories with locked sharing")
		}
	default:
		return mount{}, fmt.Errorf("mount type %q is unsupported", spec.Type)
	}
	return out, nil
}

func filterPaths(ignore string, paths []string) ([]string, error) {
	patterns, err := ignorefile.ReadAll(strings.NewReader(ignore))
	if err != nil {
		return nil, fmt.Errorf("read ignore patterns: %w", err)
	}
	matcher, err := patternmatcher.New(patterns)
	if err != nil {
		return nil, fmt.Errorf("parse ignore patterns: %w", err)
	}
	included := make([]string, 0, len(paths))
	for _, candidate := range paths {
		ignored, err := matcher.MatchesOrParentMatches(candidate)
		if err != nil {
			return nil, fmt.Errorf("match ignore patterns for %q: %w", candidate, err)
		}
		if !ignored {
			included = append(included, candidate)
		}
	}
	return included, nil
}
