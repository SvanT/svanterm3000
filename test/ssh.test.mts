// The built-in SSH client's host checks (src/ssh.ts). It refuses to connect
// unless the server's key is in known_hosts, so the matching must agree with
// OpenSSH's: plain, wildcard, negated and hashed host patterns, non-default
// ports, @revoked and @cert-authority markers.
import assert from "node:assert/strict";
import { createHmac, randomBytes } from "node:crypto";
import { describe, test } from "node:test";
import { knownHostKeysFrom, parseSshTarget } from "../src/ssh.ts";

const KEY_A = "AAAAC3NzaC1lZDI1NTE5AAAAIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const KEY_B = "AAAAC3NzaC1lZDI1NTE5AAAAIBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";

const hashed = (name: string): string => {
  const salt = randomBytes(20);
  return `|1|${salt.toString("base64")}|${createHmac("sha1", salt).update(name).digest("base64")}`;
};

const target = (host: string, port = 22) => ({ username: "u", host, port });
const trusted = (lines: string[], host: string, port = 22) => [...knownHostKeysFrom(lines, target(host, port)).trusted];

describe("parseSshTarget", () => {
  test("user@host", () => assert.deepEqual(parseSshTarget("svante@dev.svant.se"), { username: "svante", host: "dev.svant.se", port: 22 }));
  test("user@host:port", () => assert.deepEqual(parseSshTarget("a@b.c:2222"), { username: "a", host: "b.c", port: 2222 }));
  test("host only uses the local user name", () => assert.equal(parseSshTarget("b.c").host, "b.c"));
});

describe("known_hosts", () => {
  test("plain host, any key type", () => {
    assert.deepEqual(trusted([`dev.svant.se ssh-ed25519 ${KEY_A}`, `dev.svant.se ssh-rsa ${KEY_B}`], "dev.svant.se"), [KEY_A, KEY_B]);
  });
  test("comma-separated names, case-insensitive, comments and blanks", () => {
    assert.deepEqual(trusted(["# comment", "", `other,DEV.svant.se,1.2.3.4 ssh-ed25519 ${KEY_A} comment`], "dev.svant.se"), [KEY_A]);
  });
  test("other hosts don't match, nor do prefixes", () => {
    assert.deepEqual(trusted([`dev.svant.se.evil ssh-ed25519 ${KEY_A}`, `svant.se ssh-ed25519 ${KEY_B}`], "dev.svant.se"), []);
  });
  test("wildcards", () => {
    assert.deepEqual(trusted([`*.svant.se ssh-ed25519 ${KEY_A}`, `dev?svant.se ssh-ed25519 ${KEY_B}`], "dev.svant.se"), [KEY_A, KEY_B]);
    assert.deepEqual(trusted([`*.svant.se ssh-ed25519 ${KEY_A}`], "svant.se"), []);
  });
  test("negation overrides a match", () => {
    assert.deepEqual(trusted([`*.svant.se,!dev.svant.se ssh-ed25519 ${KEY_A}`], "dev.svant.se"), []);
  });
  test("hashed names", () => {
    assert.deepEqual(trusted([`${hashed("dev.svant.se")} ssh-ed25519 ${KEY_A}`, `${hashed("other")} ssh-ed25519 ${KEY_B}`], "dev.svant.se"), [KEY_A]);
  });
  test("non-default port uses [host]:port", () => {
    const lines = [`dev.svant.se ssh-ed25519 ${KEY_A}`, `[dev.svant.se]:2222 ssh-ed25519 ${KEY_B}`, hashed("[dev.svant.se]:2222") + ` ssh-rsa ${KEY_A}`];
    assert.deepEqual(trusted(lines, "dev.svant.se", 2222), [KEY_B, KEY_A]);
    assert.deepEqual(trusted(lines, "dev.svant.se"), [KEY_A]);
  });
  test("@revoked keys are revoked, not trusted; @cert-authority is ignored", () => {
    const keys = knownHostKeysFrom([`@revoked dev.svant.se ssh-ed25519 ${KEY_A}`, `@cert-authority dev.svant.se ssh-ed25519 ${KEY_B}`], target("dev.svant.se"));
    assert.deepEqual([...keys.trusted], []);
    assert.deepEqual([...keys.revoked], [KEY_A]);
  });
  test("CRLF lines and malformed lines", () => {
    assert.deepEqual(trusted([`dev.svant.se ssh-ed25519 ${KEY_A}\r`, "dev.svant.se ssh-ed25519", "|1|bad dev.svant.se x"], "dev.svant.se"), [KEY_A]);
  });
});
