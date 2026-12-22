package main

import (
	"bytes"
	"encoding/binary"
	"testing"
)

func testFrame(payload []byte) []byte {
	// Timestamp, ID, empty dependencies and empty emitter, then payload length.
	frame := make([]byte, 4+48)
	binary.LittleEndian.PutUint32(frame, uint32(48+len(payload)))
	binary.LittleEndian.PutUint64(frame[44:], uint64(len(payload)))
	return append(frame, payload...)
}

func testDecision() []byte {
	var p bytes.Buffer
	writeString := func(s string) {
		p.Write(binary.LittleEndian.AppendUint64(nil, uint64(len(s))))
		p.WriteString(s)
	}
	writeString("key")
	writeString("worker-1")
	p.Write(make([]byte, 8)) // score
	writeString("semantic")
	writeString("cold start")
	p.Write(make([]byte, 5)) // no snapshot
	return p.Bytes()
}

func TestSummarizeStream(t *testing.T) {
	empty, err := summarizeStream(bytes.NewReader(nil))
	if err != nil || empty.TotalEvents != 0 {
		t.Fatal("empty log", empty, err)
	}
	data := append(testFrame(nil), testFrame(testDecision())...)
	report, err := summarizeStream(bytes.NewReader(data))
	if err != nil || report.TotalEvents != 2 || report.UndecodableAsRouting != 1 ||
		report.RoutingDecisionsByWorker["worker-1"] != 1 ||
		report.RoutingDecisionsByStrategy["semantic"] != 1 || report.WithoutOracleSnapshot != 1 {
		t.Fatal("mixed log", report, err)
	}
}

func TestIncompleteStreamDiscardsEarlierCounts(t *testing.T) {
	first := testFrame(testDecision())
	second := testFrame(testDecision())
	for _, size := range []int{1, 3, 4, len(second) - 1} {
		report, err := summarizeStream(bytes.NewReader(append(first, second[:size]...)))
		if err == nil || report.TotalEvents != 0 {
			t.Fatalf("accepted partial frame of %d bytes: %+v", size, report)
		}
	}
}

func BenchmarkReport(b *testing.B) {
	const count = 10000
	data := bytes.Repeat(testFrame(testDecision()), count)
	b.SetBytes(int64(len(data)))
	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		report, err := summarizeStream(bytes.NewReader(data))
		if err != nil {
			b.Fatal(err)
		}
		if report.RoutingDecisionsByWorker["worker-1"] != count || report.WithoutOracleSnapshot != count {
			b.Fatal("unexpected report", report)
		}
	}
}
