package main

import (
	"context"
	"flag"
	"fmt"
	"strings"
	"time"

	"github.com/syaro/copysync/internal/protocol"
)

// cmdPool sets this device's share pool. Clips with "all" targets only route
// among devices in the same pool, so pools partition who shares with whom.
func cmdPool(args []string) error {
	fs := flag.NewFlagSet("pool", flag.ExitOnError)
	cfgPath := fs.String("config", defaultConfigPath(), "config file path")
	// Accept the pool NAME positional before OR after flags (Go's flag package
	// otherwise stops parsing at the first positional).
	var name string
	var rest []string
	for _, a := range args {
		if name == "" && !strings.HasPrefix(a, "-") {
			name = a
			continue
		}
		rest = append(rest, a)
	}
	_ = fs.Parse(rest)
	if name == "" {
		return fmt.Errorf("usage: copyctl pool NAME [--config FILE]")
	}
	cfg, err := loadConfig(*cfgPath)
	if err != nil {
		return fmt.Errorf("load config (run `copyctl pair` first): %w", err)
	}
	cl, err := newClient(cfg, nil)
	if err != nil {
		return err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	conn, ok, err := cl.connect(ctx)
	if err != nil {
		return err
	}
	defer conn.CloseNow()
	if err := writeMsg(ctx, conn, protocol.TypeSetPool, protocol.SetPool{Pool: name}); err != nil {
		return err
	}
	// Wait for the server's verdict: it rejects an invalid name with an `error`
	// frame and confirms a change by broadcasting our own presence with the new
	// pool. (Before, we printed success before any reply.)
	rctx, rcancel := context.WithTimeout(ctx, 3*time.Second)
	defer rcancel()
	for {
		env, err := readMsg(rctx, conn)
		if err != nil {
			fmt.Printf("set pool to %q on %q (no confirmation received)\n", name, ok.ServerName)
			return nil
		}
		switch env.T {
		case protocol.TypeError:
			var e protocol.Error
			_ = env.Decode(&e)
			return fmt.Errorf("server rejected pool %q: %s (%s)", name, e.Message, e.Code)
		case protocol.TypePresence:
			var p protocol.Presence
			if env.Decode(&p) == nil && string(p.Device.ID) == cfg.DeviceID && p.Device.Pool == name {
				fmt.Printf("set pool to %q on %q\n", name, ok.ServerName)
				return nil
			}
		}
	}
}
