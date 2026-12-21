import { describe, expect, it } from "vitest";
import { bytes, isTerminal, scrub } from "./format";
import { classify } from "./api";

describe("format", () => {
  it("formats sizes", () => {
    expect(bytes(null)).toBe("unknown");
    expect(bytes(512)).toBe("512 B");
    expect(bytes(1536)).toBe("1.5 KiB");
  });
  it("redacts secret-looking text", () => {
    expect(scrub("Authorization: abcdefghijkl")).toContain("[redacted]");
    expect(scrub("-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----")).toBe("[redacted key]");
    expect(scrub("plain line")).toBe("plain line");
  });
  it("knows terminal states", () => {
    expect(isTerminal("COMPLETED")).toBe(true);
    expect(isTerminal("BUILDING")).toBe(false);
  });
  it("classifies offline and auth errors", () => {
    expect(classify("OFFLINE: worker unreachable")).toBe("offline");
    expect(classify("AUTH: rejected")).toBe("auth");
    expect(classify("boom")).toBe("error");
  });
});
