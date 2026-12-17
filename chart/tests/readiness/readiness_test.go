// Package readiness evaluates the class readiness expression over a
// StatefulSet bound as dynamic values, where an annotation is a string
// whatever it holds.
package readiness

import (
	"encoding/json"
	"os"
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

func TestReadinessVectors(t *testing.T) {
	var r readiness
	load(t, "../../readiness.json", &r)
	if r.APIVersion != "apps/v1" || r.Kind != "StatefulSet" {
		t.Fatalf("readiness is over %s %s, not a StatefulSet", r.APIVersion, r.Kind)
	}
	env, err := cel.NewEnv(
		cel.Variable("metadata", cel.DynType),
		cel.Variable("spec", cel.DynType),
		cel.Variable("status", cel.DynType),
	)
	if err != nil {
		t.Fatal(err)
	}
	ast, iss := env.Compile(r.Ready)
	if iss.Err() != nil {
		t.Fatalf("compile %q: %v", r.Ready, iss.Err())
	}
	prg, err := env.Program(ast)
	if err != nil {
		t.Fatal(err)
	}
	var vectors []vector
	load(t, "vectors.json", &vectors)
	for _, v := range vectors {
		t.Run(v.Name, func(t *testing.T) {
			in := map[string]any{"metadata": map[string]any{}, "spec": map[string]any{}, "status": map[string]any{}}
			for k, o := range v.Object {
				in[k] = integers(o)
			}
			out, _, err := prg.Eval(in)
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
