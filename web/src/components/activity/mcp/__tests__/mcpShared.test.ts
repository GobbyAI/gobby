import { describe, expect, it } from "vitest";

import { healthToStatusKind } from "../mcpShared";

describe("healthToStatusKind", () => {
  it("shows a server nothing has observed as neutral, never as an error", () => {
    expect(healthToStatusKind("unknown")).toBe("info");
  });

  it("keeps the observed health states", () => {
    expect(healthToStatusKind("healthy")).toBe("success");
    expect(healthToStatusKind("degraded")).toBe("warning");
    expect(healthToStatusKind("unhealthy")).toBe("error");
  });
});
