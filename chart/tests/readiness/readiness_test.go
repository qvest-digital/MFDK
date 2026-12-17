// Package readiness evaluates the class readiness expression over a
// StatefulSet bound as dynamic values, where an annotation is a string
// whatever it holds.
package readiness

import (
	"encoding/json"
	"os"
	"strings"
	"testing"

	"github.com/google/cel-go/cel"
)

type readiness struct {
	APIVersion string `json:"apiVersion"`
	Kind       string `json:"kind"`
	Ready      string `json:"ready"`
}

type vector struct {
	Name   string         `json:"name"`
	Object map[string]any `json:"object"`
	// Ready is true or false, or null where evaluation fails.
	Ready *bool `json:"ready"`
}

func load(t *testing.T, path string, v any) {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(b, v); err != nil {
		t.Fatalf("%s: %v", path, err)
	}
}

// integers turns the float64 of a JSON number into the int64 an
// unstructured object holds.
func integers(v any) any {
	switch v := v.(type) {
	case map[string]any:
		for k, e := range v {
			v[k] = integers(e)
		}
	case float64:
		if v == float64(int64(v)) {
			return int64(v)
		}
	}
	return v
}

func program(t *testing.T, expr string) cel.Program {
	t.Helper()
	env, err := cel.NewEnv(
		cel.Variable("metadata", cel.DynType),
		cel.Variable("spec", cel.DynType),
		cel.Variable("status", cel.DynType),
	)
	if err != nil {
		t.Fatal(err)
	}
	ast, iss := env.Compile(expr)
	if iss.Err() != nil {
		t.Fatalf("compile %q: %v", expr, iss.Err())
	}
	prg, err := env.Program(ast)
	if err != nil {
		t.Fatal(err)
	}
	return prg
}

func inputs(v vector) map[string]any {
	in := map[string]any{"metadata": map[string]any{}, "spec": map[string]any{}, "status": map[string]any{}}
	for k, o := range v.Object {
		in[k] = integers(o)
	}
	return in
}

func shipped(t *testing.T) readiness {
	var r readiness
	load(t, "../../readiness.json", &r)
	if r.APIVersion != "apps/v1" || r.Kind != "StatefulSet" {
		t.Fatalf("readiness is over %s %s, not a StatefulSet", r.APIVersion, r.Kind)
	}
	return r
}

// TestBareIntErrors pins why the expression wraps the annotation in
// string(): over dynamic values int() of the annotation alone has no
// overload, so the same vectors that evaluate with string() all fail.
func TestBareIntErrors(t *testing.T) {
	r := shipped(t)
	bare := strings.Replace(r.Ready, "int(string(metadata.annotations['mfdk.qvest-digital.com/ready-min']))", "int(metadata.annotations['mfdk.qvest-digital.com/ready-min'])", 1)
	if bare == r.Ready {
		t.Fatalf("the shipped expression has no int(string(...)) to strip: %s", r.Ready)
	}
	var vectors []vector
	load(t, "vectors.json", &vectors)
	bound, withString := program(t, bare), program(t, r.Ready)
	for _, v := range vectors {
		if v.Ready == nil {
			continue
		}
		if _, _, err := withString.Eval(inputs(v)); err != nil {
			t.Fatalf("%s: the shipped form fails: %v", v.Name, err)
		}
		out, _, err := bound.Eval(inputs(v))
		if err == nil || !strings.Contains(err.Error(), "no such overload") {
			t.Fatalf("%s: bare int() evaluated to %v (%v), want no such overload", v.Name, out, err)
		}
	}
}

func TestReadinessVectors(t *testing.T) {
	r := shipped(t)
	prg := program(t, r.Ready)
	var vectors []vector
	load(t, "vectors.json", &vectors)
	for _, v := range vectors {
		t.Run(v.Name, func(t *testing.T) {
			out, _, err := prg.Eval(inputs(v))
			switch {
			case v.Ready == nil && err == nil:
				t.Fatalf("evaluated to %v, want an error", out)
			case v.Ready == nil:
			case err != nil:
				t.Fatalf("want %v: %v", *v.Ready, err)
			case out.Value() != *v.Ready:
				t.Fatalf("evaluated to %v, want %v", out, *v.Ready)
			}
		})
	}
}
