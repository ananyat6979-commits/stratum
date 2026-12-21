package eventlog

import "testing"

func TestOracleSnapshotCoverage(t *testing.T) {
	zero := 0.0
	observations := uint64(5)
	complete := RoutingDecisionPayload{
		OracleCacheHitProb:       &zero,
		OraclePredictedLatencyMs: &zero,
		OracleSLAAffinity:        &zero,
		OracleKVPressure:         &zero,
		OracleNObservations:      &observations,
	}
	tests := []struct {
		name    string
		payload RoutingDecisionPayload
		full    bool
		partial bool
	}{
		{name: "absent"},
		{name: "complete with zero-valued signals", payload: complete, full: true},
		{name: "cache estimate only", payload: RoutingDecisionPayload{OracleCacheHitProb: &zero}, partial: true},
		{name: "observation count only", payload: RoutingDecisionPayload{OracleNObservations: &observations}, partial: true},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if full := tc.payload.HasOracleSnapshot(); full != tc.full {
				t.Errorf("HasOracleSnapshot = %v, want %v", full, tc.full)
			}
			if partial := tc.payload.HasPartialOracleSnapshot(); partial != tc.partial {
				t.Errorf("HasPartialOracleSnapshot = %v, want %v", partial, tc.partial)
			}
		})
	}
}
