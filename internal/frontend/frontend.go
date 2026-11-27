package frontend

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"path"
	"strings"

	"github.com/moby/buildkit/frontend/dockerfile/instructions"
	"github.com/moby/buildkit/frontend/dockerfile/linter"
	"github.com/moby/buildkit/frontend/dockerfile/parser"
	"github.com/moby/buildkit/frontend/dockerfile/shell"
	"github.com/moby/patternmatcher"
	"github.com/moby/patternmatcher/ignorefile"
)

const protocolVersion = 1

type request struct {
	Version   int      `json:"version"`
	Operation string   `json:"operation"`
	Recipe    string   `json:"recipe"`
	Env       []string `json:"env"`
	Workdir   string   `json:"workdir"`
	Patterns  string   `json:"patterns"`
	Paths     []string `json:"paths"`
}

type response struct {
	Version      int            `json:"version"`
	Base         string         `json:"base,omitempty"`
	Instructions *[]instruction `json:"instructions,omitempty"`
	Included     *[]string      `json:"included,omitempty"`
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
		stage, err := parseRecipe(req.Recipe)
		if err != nil {
			return response{}, err
		}
		result := response{Base: stage.BaseName}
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

func parseRecipe(recipe string) (instructions.Stage, error) {
	data := []byte(recipe)
	if _, _, location, ok := parser.DetectSyntax(data); ok {
		return instructions.Stage{}, fmt.Errorf("line %d: # syntax is unsupported in M1", max(1, location[0].Start.Line))
	}
	for _, key := range []string{"escape", "check"} {
		if _, _, location, ok := parser.ParseDirective(key, data); ok {
			return instructions.Stage{}, fmt.Errorf("line %d: # %s is unsupported in M1", location[0].Start.Line, key)
		}
	}
	parsed, err := parser.Parse(strings.NewReader(recipe))
	if err != nil {
		var located *parser.LocationError
		if errors.As(err, &located) && len(located.Locations) > 0 && len(located.Locations[0]) > 0 {
			return instructions.Stage{}, fmt.Errorf("line %d: %w", max(1, located.Locations[0][0].Start.Line), err)
		}
		return instructions.Stage{}, err
	}
	for _, node := range parsed.AST.Children {
		op := strings.ToUpper(node.Value)
		switch op {
		case "FROM", "RUN", "COPY", "WORKDIR", "ENV", "CMD":
		default:
			return instructions.Stage{}, fmt.Errorf("line %d: %s is unsupported in M1", node.StartLine, op)
		}
		if len(node.Flags) > 0 {
			return instructions.Stage{}, fmt.Errorf("line %d: %s options are unsupported in M1", node.StartLine, op)
		}
		if len(node.Heredocs) > 0 {
			return instructions.Stage{}, fmt.Errorf("line %d: %s heredocs are unsupported in M1", node.StartLine, op)
		}
	}
	stages, _, err := instructions.Parse(parsed.AST, linter.New(&linter.Config{SkipAll: true}))
	if err != nil {
		return instructions.Stage{}, err
	}
	if len(stages) != 1 {
		return instructions.Stage{}, errors.New("a build needs exactly one FROM stage in M1")
	}
	stage := stages[0]
	line := stage.Location[0].Start.Line
	if stage.Name != "" {
		return instructions.Stage{}, fmt.Errorf("line %d: FROM aliases are unsupported in M1", line)
	}
	if strings.EqualFold(stage.BaseName, "scratch") || strings.Contains(stage.BaseName, "$") {
		return instructions.Stage{}, fmt.Errorf("line %d: FROM requires a literal native image reference in M1", line)
	}
	for _, cmd := range stage.Commands {
		switch typed := cmd.(type) {
		case *instructions.RunCommand:
			if len(typed.CmdLine) == 0 || typed.CmdLine[0] == "" {
				return instructions.Stage{}, fmt.Errorf("line %d: RUN requires a command", cmd.Location()[0].Start.Line)
			}
		case *instructions.CmdCommand:
			if typed.PrependShell && len(typed.CmdLine) == 0 {
				return instructions.Stage{}, fmt.Errorf("line %d: CMD requires a command or JSON array", cmd.Location()[0].Start.Line)
			}
		}
	}
	return stage, nil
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
