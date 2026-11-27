package config

import "testing"

func TestMigrateLegacyQueueDefaults(t *testing.T) {
	s := RuntimeSettings{QueueDepthPerDevice: 200, QueueItemTTLSeconds: 72 * 3600}
	s.MigrateLegacyQueueDefaults()
	if s.QueueDepthPerDevice != 20 || s.QueueItemTTLSeconds != 3600 {
		t.Fatalf("legacy defaults not migrated: %+v", s)
	}
	custom := RuntimeSettings{QueueDepthPerDevice: 200, QueueItemTTLSeconds: 600}
	custom.MigrateLegacyQueueDefaults()
	if custom.QueueDepthPerDevice != 200 || custom.QueueItemTTLSeconds != 600 {
		t.Fatalf("customised values must be kept: %+v", custom)
	}
}
