package main

import (
	"errors"
	"fmt"
	"os"
	"os/signal"
	"sync/atomic"
	"syscall"

	"burnbox/internal/cli"
	"burnbox/internal/version"
)

// Print friendly usage banner when no args or --help
func printUsage() {
	fmt.Println("BurnBox - Unprivileged namespace sandbox and RAM wipe engine")
	fmt.Println()
	fmt.Println("Usage:")
	fmt.Println("  burnbox open <file-or-url> [--offline] [--ram <mb>] [--copy-in <host_path>...]")
	fmt.Println("  burnbox open <url> [--offline] [--ram <mb>]")
	fmt.Println("  burnbox doctor   Run host readiness checks")
	fmt.Println("  burnbox list     List active RAM workspaces and their PIDs")
	fmt.Println("  burnbox kill <pid_or_name>   SIGTERM a session to trigger the safe scrub")
	fmt.Println()
	fmt.Println("Flags:")
	fmt.Println("  --offline, -o    Run in offline mode (no network namespace)")
	fmt.Println("  --online         Force online mode (overrides an offline config default)")
	fmt.Println("  --ram <mb>       Size of the tmpfs RAM directory in mebibytes (default: 512)")
	fmt.Println("  --copy-in        Repeatable. Stage a host file into the sandbox workspace.")
	fmt.Println("  --screenshot <path>  Request a screenshot artifact from the viewer")
	fmt.Println()
	fmt.Println("Commands:")
	fmt.Println("  open <file-or-url>    Open a file or URL in the sandbox")
	fmt.Println("  doctor               Run host readiness checks")
	fmt.Println("  list                 List active BurnBox sessions")
	fmt.Println("  kill <pid_or_name>   Stop a BurnBox session safely")
	fmt.Println()
	fmt.Println("Config: ~/.config/burnbox/config.toml (or config.json) sets default")
	fmt.Println("        mode and ram_mb; CLI flags override them.")
	fmt.Println()
	fmt.Println("💡 Tip: Run ./scripts/install.sh to add BurnBox to your 'Open With' context menu.")
	fmt.Println("💡 Tip: Run burnbox doctor to verify your host setup.")
}

// Print version and exit
func printVersion() {
	fmt.Printf("%s\n", version.PrintVersion())
	os.Exit(0)
}

// printDoctorBanner prints the doctor help text
func printDoctorBanner() {
	fmt.Println("burnbox doctor - Host Readiness Checks")
	fmt.Println("Run 'burnbox doctor' to check your host's suitability for BurnBox sandboxing.")
	fmt.Println("This checks AppArmor, namespace capabilities, display servers, and more.")
	fmt.Println()
}

// doctorMain runs the doctor subcommand via cli.Execute() and prints a summary.
func doctorMain() int {
	// Print the doctor banner
	printDoctorBanner()

	// Run doctor checks via cli.Execute() -> handleDoctor() -> doctorCheckFunc()
	if err := cli.Execute(); err != nil {
		fmt.Fprintf(os.Stderr, "Error: %v\n", err)
		return 1
	}

	// Print a summary line
	fmt.Println("========================================")
	fmt.Println("BurnBox Doctor complete.")
	fmt.Println("Review the output above for any FAIL entries.")
	fmt.Println("========================================")

	return 0
}

// signalExitCode maps a forwarded termination signal to the conventional
// shell exit status (128+signal number).
func signalExitCode(sig os.Signal) int {
	if sig == syscall.SIGTERM {
		return 143
	}
	return 130
}

func main() {
	// Print version and exit
	if len(os.Args) > 1 && (os.Args[1] == "--version" || os.Args[1] == "-v") {
		printVersion()
	}

	// Print friendly usage banner when no args or --help
	if len(os.Args) < 2 || os.Args[1] == "--help" || os.Args[1] == "-h" {
		printUsage()
		os.Exit(0)
	}

	// Handle the doctor subcommand
	if os.Args[1] == "doctor" {
		exitCode := doctorMain()
		os.Exit(exitCode)
	}

	// Setup signal handling for clean teardown. Forward SIGINT/SIGTERM to the
	// running burnbox-core so it performs its signal-safe scrub and emits the
	// wiped line; do NOT exit here, because that would orphan the sandbox and
	// leave /dev/shm/burnbox-<pid> behind. handleOpen returns once the core has
	// exited, and the code below then reports an interrupted status.
	sigChan := make(chan os.Signal, 1)
	signal.Notify(sigChan, os.Interrupt, syscall.SIGTERM)
	var interrupted atomic.Int32
	go func() {
		for sig := range sigChan {
			if cli.ForwardSignal(sig) {
				interrupted.Store(int32(signalExitCode(sig)))
			} else {
				// Nothing running to forward to: report the conventional code.
				os.Exit(signalExitCode(sig))
			}
		}
	}()

	err := cli.Execute()
	if err == nil {
		return
	}
	fmt.Fprintf(os.Stderr, "Error: %v\n", err)
	// Preserve the sandbox exit code (1 runtime, 2 namespace, 3 seccomp), but
	// report the interrupted code when a signal caused the teardown.
	if code := interrupted.Load(); code != 0 {
		os.Exit(int(code))
	}
	var coded interface{ ExitCode() int }
	if errors.As(err, &coded) && coded.ExitCode() != 0 {
		os.Exit(coded.ExitCode())
	}
	os.Exit(1)
}
