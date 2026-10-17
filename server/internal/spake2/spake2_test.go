package spake2

import (
	"bytes"
	"encoding/hex"
	"math/big"
	"testing"
)

func unhex(t *testing.T, s string) []byte {
	b, err := hex.DecodeString(s)
	if err != nil {
		t.Fatal(err)
	}
	return b
}

// RFC 9382 Appendix C, first P-256/SHA-256/HKDF/HMAC vector (A="server", B="client").
func TestRFC9382Vector(t *testing.T) {
	w := new(big.Int).SetBytes(unhex(t, "2ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5f"))
	x := new(big.Int).SetBytes(unhex(t, "43dd0fd7215bdcb482879fca3220c6a968e66d70b1356cac18bb26c84a78d729"))
	y := new(big.Int).SetBytes(unhex(t, "dcb60106f276b02606d8ef0a328c02e4b629f84f89786af5befb0bc75b6e66be"))
	idA, idB := []byte("server"), []byte("client")
	a := StartScalar(RoleA, idA, idB, w, x)
	b := StartScalar(RoleB, idA, idB, w, y)
	if got := hex.EncodeToString(a.Msg()); got != "04a56fa807caaa53a4d28dbb9853b9815c61a411118a6fe516a8798434751470f9010153ac33d0d5f2047ffdb1a3e42c9b4e6be662766e1eeb4116988ede5f912c" {
		t.Fatalf("pA = %s", got)
	}
	if got := hex.EncodeToString(b.Msg()); got != "0406557e482bd03097ad0cbaa5df82115460d951e3451962f1eaf4367a420676d09857ccbc522686c83d1852abfa8ed6e4a1155cf8f1543ceca528afb591a1e0b7" {
		t.Fatalf("pB = %s", got)
	}
	ka, err := a.Finish(b.Msg())
	if err != nil {
		t.Fatal(err)
	}
	kb, err := b.Finish(a.Msg())
	if err != nil {
		t.Fatal(err)
	}
	wantTT := "06000000000000007365727665720600000000000000636c69656e74410000000000000004a56fa807caaa53a4d28dbb9853b9815c61a411118a6fe516a8798434751470f9010153ac33d0d5f2047ffdb1a3e42c9b4e6be662766e1eeb4116988ede5f912c41000000000000000406557e482bd03097ad0cbaa5df82115460d951e3451962f1eaf4367a420676d09857ccbc522686c83d1852abfa8ed6e4a1155cf8f1543ceca528afb591a1e0b741000000000000000412af7e89717850671913e6b469ace67bd90a4df8ce45c2af19010175e37eed69f75897996d539356e2fa6a406d528501f907e04d97515fbe83db277b715d332520000000000000002ee57912099d31560b3a44b1184b9b4866e904c49d12ac5042c97dca461b1a5f"
	if got := hex.EncodeToString(ka.TT); got != wantTT {
		t.Fatalf("TT =\n%s\nwant\n%s", got, wantTT)
	}
	if !bytes.Equal(ka.TT, kb.TT) {
		t.Fatal("transcripts differ")
	}
	checks := map[string][2]string{
		"Ke":    {hex.EncodeToString(ka.Ke), "0e0672dc86f8e45565d338b0540abe69"},
		"Ka":    {hex.EncodeToString(ka.Ka), "15bdf72e2b35b5c9e5663168e960a91b"},
		"KcA":   {hex.EncodeToString(ka.KcA), "00c12546835755c86d8c0db7851ae86f"},
		"KcB":   {hex.EncodeToString(ka.KcB), "a9fa3406c3b781b93d804485430ca27a"},
		"ConfA": {hex.EncodeToString(ka.ConfA), "58ad4aa88e0b60d5061eb6b5dd93e80d9c4f00d127c65b3b35b1b5281fee38f0"},
		"ConfB": {hex.EncodeToString(ka.ConfB), "d3e2e547f1ae04f2dbdbf0fc4b79f8ecff2dff314b5d32fe9fcef2fb26dc459b"},
	}
	for name, c := range checks {
		if c[0] != c[1] {
			t.Errorf("%s = %s, want %s", name, c[0], c[1])
		}
	}
	if err := ka.Verify(RoleA, kb.ConfB); err != nil {
		t.Fatal(err)
	}
	if err := kb.Verify(RoleB, ka.ConfA); err != nil {
		t.Fatal(err)
	}
}

func TestRandomRoundTripAndWrongPassword(t *testing.T) {
	w := W("12345678", "srv_x", "042")
	a, err := Start(RoleA, []byte("dev"), []byte("srv_x"), w)
	if err != nil {
		t.Fatal(err)
	}
	b, err := Start(RoleB, []byte("dev"), []byte("srv_x"), w)
	if err != nil {
		t.Fatal(err)
	}
	ka, _ := a.Finish(b.Msg())
	kb, _ := b.Finish(a.Msg())
	if !bytes.Equal(ka.Ke, kb.Ke) || ka.Verify(RoleA, kb.ConfB) != nil || kb.Verify(RoleB, ka.ConfA) != nil {
		t.Fatal("honest round trip failed")
	}
	// Wrong code on one side: keys differ and confirmation fails both ways.
	bad, _ := Start(RoleA, []byte("dev"), []byte("srv_x"), W("12345679", "srv_x", "042"))
	kbad, _ := bad.Finish(b.Msg())
	kb2, _ := b.Finish(bad.Msg())
	if bytes.Equal(kbad.Ke, kb2.Ke) || kb2.Verify(RoleB, kbad.ConfA) == nil || kbad.Verify(RoleA, kb2.ConfB) == nil {
		t.Fatal("wrong password was accepted")
	}
	// Garbage / off-curve peer message is rejected.
	if _, err := a.Finish(make([]byte, 65)); err == nil {
		t.Fatal("accepted a non-point")
	}
	if _, err := a.Finish(nil); err == nil {
		t.Fatal("accepted an empty message")
	}
}
