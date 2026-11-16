package metera

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"reflect"
	"testing"
)

// The tracked kernel is the same artifact a non-Rust host loads. These golden
// cases compare what wazero gets back with the results the native Rust golden
// test and the checked-in fixture agree on.
const (
	goldenKernelPath  = "../../crates/metera-sdk/wasm/metera.wasm"
	goldenFixturePath = "../../crates/metera-wasm/tests/fixtures/kernel-golden.json"
)

type goldenNormalizeCase struct {
	Name     string            `json:"name"`
	Spec     json.RawMessage   `json:"spec"`
	Records  []json.RawMessage `json:"records"`
	Expected struct {
		OK    json.RawMessage `json:"ok"`
		Error string          `json:"error"`
	} `json:"expected"`
}

type goldenAdvanceCase struct {
	Name         string          `json:"name"`
	Previous     json.RawMessage `json:"previous"`
	Current      json.RawMessage `json:"current"`
	CountInitial bool            `json:"countInitial"`
	Expected     struct {
		OK    json.RawMessage `json:"ok"`
		Error string          `json:"error"`
	} `json:"expected"`
}

type goldenWindowCase struct {
	Name     string          `json:"name"`
	Params   json.RawMessage `json:"params"`
	Dates    []string        `json:"dates"`
	Expected json.RawMessage `json:"expected"`
}

type goldenFixture struct {
	Window    []goldenWindowCase    `json:"window"`
	Normalize []goldenNormalizeCase `json:"normalize"`
	Advance   []goldenAdvanceCase   `json:"advance"`
}

func loadGolden(t *testing.T) (*Kernel, goldenFixture) {
	t.Helper()
	wasm, err := os.ReadFile(goldenKernelPath)
	if err != nil {
		t.Fatalf("read kernel: %v", err)
	}
	kernel, err := New(context.Background(), wasm)
	if err != nil {
		t.Fatalf("instantiate kernel: %v", err)
	}
	t.Cleanup(func() { _ = kernel.Close(context.Background()) })
	encoded, err := os.ReadFile(goldenFixturePath)
	if err != nil {
		t.Fatalf("read fixture: %v", err)
	}
	var fixture goldenFixture
	if err := json.Unmarshal(encoded, &fixture); err != nil {
		t.Fatalf("decode fixture: %v", err)
	}
	return kernel, fixture
}

func goldenCall(t *testing.T, kernel *Kernel, operation string, payload any) (json.RawMessage, error) {
	t.Helper()
	encoded, err := json.Marshal(payload)
	if err != nil {
		t.Fatalf("encode %s payload: %v", operation, err)
	}
	return kernel.Call(context.Background(), operation, encoded)
}

func decodeGolden(t *testing.T, raw json.RawMessage) any {
	t.Helper()
	var value any
	if err := json.Unmarshal(raw, &value); err != nil {
		t.Fatalf("decode result %s: %v", raw, err)
	}
	return value
}

func requireGoldenEqual(t *testing.T, name string, actual json.RawMessage, expected json.RawMessage) {
	t.Helper()
	got := decodeGolden(t, actual)
	want := decodeGolden(t, expected)
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("%s: wasm result differs from the native golden result\n got: %#v\nwant: %#v", name, got, want)
	}
}

func requireGoldenRefusal(t *testing.T, name string, err error, code string) {
	t.Helper()
	var refused *RefusedError
	if !errors.As(err, &refused) {
		t.Fatalf("%s: expected refusal %q, got %v", name, code, err)
	}
	if refused.Code != code {
		t.Fatalf("%s: expected refusal %q, got %q", name, code, refused.Code)
	}
}

func TestGoldenWindowProjection(t *testing.T) {
	kernel, fixture := loadGolden(t)
	if len(fixture.Window) == 0 {
		t.Fatal("fixture has no window cases")
	}
	for _, test := range fixture.Window {
		result, err := goldenCall(t, kernel, "window.project", map[string]any{
			"params": test.Params,
			"dates":  test.Dates,
		})
		if err != nil {
			t.Fatalf("%s: %v", test.Name, err)
		}
		requireGoldenEqual(t, test.Name, result, test.Expected)
	}
}

func TestGoldenNormalization(t *testing.T) {
	kernel, fixture := loadGolden(t)
	if len(fixture.Normalize) == 0 {
		t.Fatal("fixture has no normalize cases")
	}
	for _, test := range fixture.Normalize {
		result, err := goldenCall(t, kernel, "store.normalize", map[string]any{
			"spec":    test.Spec,
			"records": test.Records,
		})
		if test.Expected.Error != "" {
			requireGoldenRefusal(t, test.Name, err, test.Expected.Error)
			continue
		}
		if err != nil {
			t.Fatalf("%s: %v", test.Name, err)
		}
		var body struct {
			Sessions []json.RawMessage `json:"sessions"`
		}
		if err := json.Unmarshal(result, &body); err != nil {
			t.Fatalf("%s: decode sessions: %v", test.Name, err)
		}
		if len(body.Sessions) != 1 {
			t.Fatalf("%s: expected one session, got %d", test.Name, len(body.Sessions))
		}
		requireGoldenEqual(t, test.Name, body.Sessions[0], test.Expected.OK)
	}
}

func TestGoldenAdvance(t *testing.T) {
	kernel, fixture := loadGolden(t)
	if len(fixture.Advance) == 0 {
		t.Fatal("fixture has no advance cases")
	}
	for _, test := range fixture.Advance {
		previous := test.Previous
		if len(previous) == 0 {
			previous = json.RawMessage("null")
		}
		result, err := goldenCall(t, kernel, "store.advance", map[string]any{
			"series": []map[string]any{{
				"previous":     previous,
				"current":      test.Current,
				"countInitial": test.CountInitial,
			}},
		})
		if test.Expected.Error != "" {
			requireGoldenRefusal(t, test.Name, err, test.Expected.Error)
			continue
		}
		if err != nil {
			t.Fatalf("%s: %v", test.Name, err)
		}
		var body struct {
			Advances []json.RawMessage `json:"advances"`
		}
		if err := json.Unmarshal(result, &body); err != nil {
			t.Fatalf("%s: decode advances: %v", test.Name, err)
		}
		if len(body.Advances) != 1 {
			t.Fatalf("%s: expected one advance, got %d", test.Name, len(body.Advances))
		}
		requireGoldenEqual(t, test.Name, body.Advances[0], test.Expected.OK)
	}
}
