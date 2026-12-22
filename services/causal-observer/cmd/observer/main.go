// Package main summarizes Stratum routing decisions from a closed event log.
// The Rust exporter owns redb access. Only fully read, successful exports
// produce reports, including when optional snapshot coverage is requested.
package main

import (
	"bufio"
	"encoding/binary"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"sort"

	"github.com/stratum-project/stratum/causal-observer/internal/eventlog"
)

func main() {
	eventLogPath := flag.String("path", "", "path to a stratum event log (.redb file)")
	dumpEventsBin := flag.String(
		"dump-events-bin", "",
		"path to the built dump_events binary. If empty, runs "+
			"'cargo run --bin dump_events --' from the stratum-replay crate directory.",
	)
	stratumReplayDir := flag.String(
		"stratum-replay-dir", "",
		"path to the stratum-replay crate directory (used only when "+
			"-dump-events-bin is not set)",
	)
	oracleReport := flag.Bool("oracle-report", false, "include oracle snapshot coverage for decoded routing decisions")
	flag.Parse()

	if *eventLogPath == "" {
		fmt.Fprintln(os.Stderr, "usage: observer -path <event_log.redb> [-dump-events-bin <path> | -stratum-replay-dir <path>]")
		os.Exit(2)
	}

	report, err := readReport(*eventLogPath, *dumpEventsBin, *stratumReplayDir)
	if err != nil {
		fmt.Fprintf(os.Stderr, "stratum-causal-observer: %v\n", err)
		os.Exit(1)
	}

	report.Print(os.Stdout)
	if *oracleReport {
		report.PrintOracleCoverage(os.Stdout)
	}
}

func readReport(eventLogPath, dumpEventsBin, stratumReplayDir string) (Report, error) {
	var cmd *exec.Cmd
	if dumpEventsBin != "" {
		cmd = exec.Command(dumpEventsBin, "--path", eventLogPath)
	} else {
		if stratumReplayDir == "" {
			return Report{}, fmt.Errorf("either -dump-events-bin or -stratum-replay-dir must be set")
		}
		cmd = exec.Command("cargo", "run", "--quiet", "--bin", "dump_events", "--", "--path", eventLogPath)
		cmd.Dir = stratumReplayDir
	}

	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return Report{}, fmt.Errorf("creating stdout pipe: %w", err)
	}
	cmd.Stderr = os.Stderr // pass dump_events' own diagnostic output straight through

	if err := cmd.Start(); err != nil {
		return Report{}, fmt.Errorf("starting dump_events: %w", err)
	}

	report, readErr := summarizeStream(stdout)
	if readErr != nil {
		// Let a writer blocked on a full pipe observe the reader's exit.
		_ = stdout.Close()
	}
	waitErr := cmd.Wait()
	if readErr != nil {
		return Report{}, fmt.Errorf("decoding dump_events output: %w", readErr)
	}
	if waitErr != nil {
		return Report{}, fmt.Errorf("dump_events exited with error: %w", waitErr)
	}
	return report, nil
}

// Each frame has a little-endian u32 byte length. Limit reads to that
// frame and keep only the current event and the aggregate counters.
func summarizeStream(r io.Reader) (Report, error) {
	report := Report{
		RoutingDecisionsByWorker:   map[string]int{},
		RoutingDecisionsByStrategy: map[string]int{},
	}
	frame := io.LimitedReader{R: bufio.NewReader(r)}
	var prefix [4]byte
	for {
		_, err := io.ReadFull(frame.R, prefix[:])
		if err == io.EOF {
			return report, nil
		}
		if err != nil {
			return Report{}, fmt.Errorf("reading length prefix: %w", err)
		}
		frame.N = int64(binary.LittleEndian.Uint32(prefix[:]))
		event, err := eventlog.DecodeReplayEvent(&frame)
		if err != nil {
			return Report{}, fmt.Errorf("decoding event %d: %w", report.TotalEvents+1, err)
		}
		if frame.N != 0 {
			return Report{}, fmt.Errorf("event %d: %d unconsumed frame bytes", report.TotalEvents+1, frame.N)
		}
		report.observe(event)
	}
}

// Report is the summary this service produces from a real event log.
type Report struct {
	TotalEvents                int
	UndecodableAsRouting       int
	RoutingDecisionsByWorker   map[string]int
	RoutingDecisionsByStrategy map[string]int
	WithOracleSnapshot         int
	WithoutOracleSnapshot      int
	PartialOracleSnapshot      int
}

func (r *Report) observe(event eventlog.ReplayEvent) {
	r.TotalEvents++
	payload, err := eventlog.DecodeRoutingDecisionPayload(event.Payload)
	if err != nil {
		// Ingress and other event kinds are opaque at this layer.
		r.UndecodableAsRouting++
		return
	}
	r.RoutingDecisionsByWorker[payload.SelectedWorkerID]++
	r.RoutingDecisionsByStrategy[payload.StrategyName]++
	switch {
	case payload.HasOracleSnapshot():
		r.WithOracleSnapshot++
	case payload.HasPartialOracleSnapshot():
		r.PartialOracleSnapshot++
	default:
		r.WithoutOracleSnapshot++
	}
}

func (r Report) Print(w io.Writer) {
	fmt.Fprintf(w, "stratum-causal-observer report\n")
	fmt.Fprintf(w, "===============================\n")
	fmt.Fprintf(w, "total events in log:                %d\n", r.TotalEvents)
	fmt.Fprintf(w, "events not decodable as routing:     %d\n", r.UndecodableAsRouting)
	fmt.Fprintf(w, "\nrouting decisions by worker:\n")
	printSortedCounts(w, r.RoutingDecisionsByWorker)
	fmt.Fprintf(w, "\nrouting decisions by strategy:\n")
	printSortedCounts(w, r.RoutingDecisionsByStrategy)
}

// PrintOracleCoverage reports coverage among decoded routing decisions.
func (r Report) PrintOracleCoverage(w io.Writer) {
	fmt.Fprintln(w, "\noracle snapshots in decoded routing decisions:")
	fmt.Fprintf(w, "  complete: %d\n", r.WithOracleSnapshot)
	fmt.Fprintf(w, "  absent:   %d\n", r.WithoutOracleSnapshot)
	fmt.Fprintf(w, "  partial:  %d\n", r.PartialOracleSnapshot)
}

func printSortedCounts(w io.Writer, counts map[string]int) {
	keys := make([]string, 0, len(counts))
	for k := range counts {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	for _, k := range keys {
		fmt.Fprintf(w, "  %-30s %d\n", k, counts[k])
	}
}
