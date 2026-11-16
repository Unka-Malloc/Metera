package metera

import (
	"encoding/json"
	"os"
	"testing"
)

// The tracked kernel is the same artifact a non-Rust backend loads. This
// fixture proves multi-hop deduplication and the exact cost/token totals cross
// the Wasm boundary unchanged.
const attributionFixturePath = "../../crates/metera-wasm/tests/fixtures/attribution-golden.json"

type attributionFixture struct {
	Records  []json.RawMessage `json:"records"`
	Expected json.RawMessage   `json:"expected"`
}

func loadAttributionFixture(t *testing.T) (*Kernel, attributionFixture) {
	t.Helper()
	wasm, err := os.ReadFile(goldenKernelPath)
	if err != nil {
		t.Fatalf("read kernel: %v", err)
	}
	kernel, err := New(t.Context(), wasm)
	if err != nil {
		t.Fatalf("instantiate kernel: %v", err)
	}
	t.Cleanup(func() { _ = kernel.Close(t.Context()) })
	encoded, err := os.ReadFile(attributionFixturePath)
	if err != nil {
		t.Fatalf("read fixture: %v", err)
	}
	var fixture attributionFixture
	if err := json.Unmarshal(encoded, &fixture); err != nil {
		t.Fatalf("decode fixture: %v", err)
	}
	if len(fixture.Records) == 0 || len(fixture.Expected) == 0 {
		t.Fatal("fixture has no records or expected summary")
	}
	return kernel, fixture
}

func TestGoldenAttributionAggregation(t *testing.T) {
	kernel, fixture := loadAttributionFixture(t)
	result, err := goldenCall(t, kernel, "attribution.aggregate", map[string]any{
		"records": fixture.Records,
	})
	if err != nil {
		t.Fatalf("attribution.aggregate: %v", err)
	}
	requireGoldenEqual(t, "attribution.aggregate", result, fixture.Expected)
}

func TestGoldenAttributionRefusal(t *testing.T) {
	kernel, fixture := loadAttributionFixture(t)
	var record map[string]any
	if err := json.Unmarshal(fixture.Records[0], &record); err != nil {
		t.Fatalf("decode record: %v", err)
	}
	record["hop"] = "notahop"
	_, err := goldenCall(t, kernel, "attribution.aggregate", map[string]any{
		"records": []any{record},
	})
	requireGoldenRefusal(t, "attribution.aggregate", err, "attribution_invalid")
}
