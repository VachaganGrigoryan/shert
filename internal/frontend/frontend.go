package frontend

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"path"
	"sort"
	"strings"

	"github.com/moby/buildkit/frontend/dockerfile/instructions"
	"github.com/moby/buildkit/frontend/dockerfile/linter"
	"github.com/moby/buildkit/frontend/dockerfile/parser"
	"github.com/moby/buildkit/frontend/dockerfile/shell"
	"github.com/moby/patternmatcher"
	"github.com/moby/patternmatcher/ignorefile"
)

const protocolVersion = 2

type request struct {
	Version   int               `json:"version"`
	Operation string            `json:"operation"`
	Recipe    string            `json:"recipe"`
	Env       []string          `json:"env"`
	Workdir   string            `json:"workdir"`
	Patterns  string            `json:"patterns"`
	Paths     []string          `json:"paths"`
	BuildArgs map[string]string `json:"build_args"`
}

type response struct {
	Version      int            `json:"version"`
	Base         string         `json:"base,omitempty"`
	Instructions *[]instruction `json:"instructions,omitempty"`
	Included     *[]string      `json:"included,omitempty"`
	Unused       []string       `json:"unused_build_args,omitempty"`
	Error        string         `json:"error,omitempty"`
}

type instruction struct {
	Op    string   `json:"op"`
	Line  int      `json:"line"`
	Args  []string `json:"args"`
	Shell bool     `json:"shell,omitempty"`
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
		stage, base, unused, err := parseRecipe(req.Recipe, req.BuildArgs)
		if err != nil {
			return response{}, err
		}
		result := response{Base: base, Unused: unused}
		if req.Operation == "resolve" {
			resolved, err := resolveInstructions(stage, req.Env, req.Workdir)
			if err != nil {
				return response{}, err
			}
			result.Instructions = &resolved
		}
		return result, nil
	case "ignore":
		included, err := filterPaths(req.Patterns, req.Paths)
		return response{Included: &included}, err
	default:
		return response{}, fmt.Errorf("unsupported operation %q", req.Operation)
	}
}

// parseRecipe returns the single stage, its base reference after meta ARG expansion,
// and the sorted build-arg keys that no meta ARG declares.
func parseRecipe(recipe string, buildArgs map[string]string) (instructions.Stage, string, []string, error) {
	data := []byte(recipe)
	if _, _, location, ok := parser.DetectSyntax(data); ok {
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: # syntax is unsupported in M2", max(1, location[0].Start.Line))
	}
	for _, key := range []string{"escape", "check"} {
		if _, _, location, ok := parser.ParseDirective(key, data); ok {
			return instructions.Stage{}, "", nil, fmt.Errorf("line %d: # %s is unsupported in M2", location[0].Start.Line, key)
		}
	}
	parsed, err := parser.Parse(strings.NewReader(recipe))
	if err != nil {
		var located *parser.LocationError
		if errors.As(err, &located) && len(located.Locations) > 0 && len(located.Locations[0]) > 0 {
			return instructions.Stage{}, "", nil, fmt.Errorf("line %d: %w", max(1, located.Locations[0][0].Start.Line), err)
		}
		return instructions.Stage{}, "", nil, err
	}
	seenFrom := false
	for _, node := range parsed.AST.Children {
		op := strings.ToUpper(node.Value)
		switch op {
		case "FROM":
			seenFrom = true
		case "ARG":
			if seenFrom {
				return instructions.Stage{}, "", nil, fmt.Errorf("line %d: ARG after FROM is unsupported in M2", node.StartLine)
			}
		case "RUN", "COPY", "WORKDIR", "ENV", "CMD":
		default:
			return instructions.Stage{}, "", nil, fmt.Errorf("line %d: %s is unsupported in M2", node.StartLine, op)
		}
		if len(node.Flags) > 0 {
			return instructions.Stage{}, "", nil, fmt.Errorf("line %d: %s options are unsupported in M2", node.StartLine, op)
		}
		if len(node.Heredocs) > 0 {
			return instructions.Stage{}, "", nil, fmt.Errorf("line %d: %s heredocs are unsupported in M2", node.StartLine, op)
		}
	}
	stages, metaArgs, err := instructions.Parse(parsed.AST, linter.New(&linter.Config{SkipAll: true}))
	if err != nil {
		return instructions.Stage{}, "", nil, err
	}
	if len(stages) != 1 {
		return instructions.Stage{}, "", nil, errors.New("a build needs exactly one FROM stage in M2")
	}
	stage := stages[0]
	line := stage.Location[0].Start.Line
	if stage.Name != "" {
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: FROM aliases are unsupported in M2", line)
	}
	// Mirrors BuildKit dockerfile2llb buildMetaArgs: an override wins whenever present, even empty.
	lexer := shell.NewLex(parsed.EscapeToken)
	var bound []string
	declared := map[string]bool{}
	for _, cmd := range metaArgs {
		for _, arg := range cmd.Args {
			declared[arg.Key] = true
			if value, ok := buildArgs[arg.Key]; ok {
				bound = append(bound, arg.Key+"="+value)
			} else if arg.Value != nil {
				result, err := lexer.ProcessWordWithMatches(*arg.Value, shell.EnvsFromSlice(bound))
				if err != nil {
					return instructions.Stage{}, "", nil, fmt.Errorf("line %d: ARG: %w", cmd.Location()[0].Start.Line, err)
				}
				bound = append(bound, arg.Key+"="+result.Result)
			}
		}
	}
	match, err := lexer.ProcessWordWithMatches(stage.BaseName, shell.EnvsFromSlice(bound))
	if err != nil {
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: FROM: %w", line, err)
	}
	// Like BuildKit, a declared but unset meta ARG expands to empty; only undeclared names fail.
	var undeclared []string
	for name := range match.Unmatched {
		if !declared[name] {
			undeclared = append(undeclared, name)
		}
	}
	if len(undeclared) > 0 {
		sort.Strings(undeclared)
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: FROM uses undeclared build arguments: %s", line, strings.Join(undeclared, ", "))
	}
	base := match.Result
	if base == "" {
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: FROM base name (%s) should not be blank", line, stage.BaseName)
	}
	if strings.EqualFold(base, "scratch") {
		return instructions.Stage{}, "", nil, fmt.Errorf("line %d: FROM scratch is unsupported in M2", line)
	}
	for _, cmd := range stage.Commands {
		switch typed := cmd.(type) {
		case *instructions.RunCommand:
			if len(typed.CmdLine) == 0 || typed.CmdLine[0] == "" {
				return instructions.Stage{}, "", nil, fmt.Errorf("line %d: RUN requires a command", cmd.Location()[0].Start.Line)
			}
		case *instructions.CmdCommand:
			if typed.PrependShell && len(typed.CmdLine) == 0 {
				return instructions.Stage{}, "", nil, fmt.Errorf("line %d: CMD requires a command or JSON array", cmd.Location()[0].Start.Line)
			}
		}
	}
	var unused []string
	for key := range buildArgs {
		if !declared[key] {
			unused = append(unused, key)
		}
	}
	sort.Strings(unused)
	return stage, base, unused, nil
}

func resolveInstructions(stage instructions.Stage, baseEnv []string, workdir string) ([]instruction, error) {
	if workdir == "" {
		workdir = "/"
	}
	if !path.IsAbs(workdir) {
		return nil, errors.New("base image working directory must be absolute")
	}
	env := append([]string(nil), baseEnv...)
	lexer := shell.NewLex('\\')
	result := make([]instruction, 0, len(stage.Commands))
	for _, cmd := range stage.Commands {
		step := instruction{Op: strings.ToUpper(cmd.Name()), Line: cmd.Location()[0].Start.Line}
		if expandable, ok := cmd.(instructions.SupportsSingleWordExpansion); ok {
			currentEnv := shell.EnvsFromSlice(env)
			err := expandable.Expand(func(word string) (string, error) {
				expanded, _, err := lexer.ProcessWord(word, currentEnv)
				return expanded, err
			})
			if err != nil {
				return nil, fmt.Errorf("line %d: %s: %w", step.Line, step.Op, err)
			}
		}
		switch typed := cmd.(type) {
		case *instructions.RunCommand:
			step.Args, step.Shell = typed.CmdLine, typed.PrependShell
		case *instructions.CmdCommand:
			step.Args, step.Shell = typed.CmdLine, typed.PrependShell
		case *instructions.CopyCommand:
			step.Args = append(typed.SourcePaths, typed.DestPath)
		case *instructions.WorkdirCommand:
			if typed.Path == "" {
				return nil, fmt.Errorf("line %d: WORKDIR requires a nonempty path", step.Line)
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
					return nil, fmt.Errorf("line %d: invalid ENV name %q", step.Line, pair.Key)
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
				return nil, fmt.Errorf("line %d: %s argument contains a NUL byte", step.Line, step.Op)
			}
		}
		result = append(result, step)
	}
	return result, nil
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
