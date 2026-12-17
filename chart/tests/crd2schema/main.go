// Command crd2schema writes the JSON Schema of each version of the
// CustomResourceDefinition on stdin into the directory given, as
// <kind>_<version>.json in lower case, the layout kubeconform reads. An
// object schema without x-kubernetes-preserve-unknown-fields is closed.
package main

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strings"

	"sigs.k8s.io/yaml"
)

type crd struct {
	Spec struct {
		Names struct {
			Kind string `json:"kind"`
		} `json:"names"`
		Versions []struct {
			Name   string `json:"name"`
			Schema struct {
				OpenAPIV3Schema map[string]any `json:"openAPIV3Schema"`
			} `json:"schema"`
		} `json:"versions"`
	} `json:"spec"`
}

func closeObjects(s map[string]any) {
	if props, ok := s["properties"].(map[string]any); ok {
		if s["x-kubernetes-preserve-unknown-fields"] != true {
			if _, set := s["additionalProperties"]; !set {
				s["additionalProperties"] = false
			}
		}
		for _, p := range props {
			if m, ok := p.(map[string]any); ok {
				closeObjects(m)
			}
		}
	}
	if items, ok := s["items"].(map[string]any); ok {
		closeObjects(items)
	}
}

func run() error {
	if len(os.Args) != 2 {
		return fmt.Errorf("usage: crd2schema <dir> < crd.yaml")
	}
	in, err := io.ReadAll(os.Stdin)
	if err != nil {
		return err
	}
	var c crd
	if err := yaml.Unmarshal(in, &c); err != nil {
		return err
	}
	if c.Spec.Names.Kind == "" || len(c.Spec.Versions) == 0 {
		return fmt.Errorf("not a CustomResourceDefinition")
	}
	for _, v := range c.Spec.Versions {
		s := v.Schema.OpenAPIV3Schema
		closeObjects(s)
		props := s["properties"].(map[string]any)
		// apiVersion, kind and metadata are the API server's, not the CRD's.
		props["metadata"] = map[string]any{"type": "object"}
		out, err := json.MarshalIndent(s, "", "  ")
		if err != nil {
			return err
		}
		name := strings.ToLower(fmt.Sprintf("%s_%s.json", c.Spec.Names.Kind, v.Name))
		if err := os.WriteFile(filepath.Join(os.Args[1], name), out, 0o644); err != nil {
			return err
		}
	}
	return nil
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, "crd2schema:", err)
		os.Exit(1)
	}
}
