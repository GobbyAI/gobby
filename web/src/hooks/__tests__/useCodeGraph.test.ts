import { renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useCodeGraph } from "../useCodeGraph";

describe("useCodeGraph", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("encodes each segment of a nested file path and keeps its slashes", async () => {
    const graph = { nodes: [], links: [] };
    const fetchMock = vi.fn(
      async (_url: string) =>
        ({ ok: true, json: async () => graph }) as Response,
    );
    vi.stubGlobal("fetch", fetchMock);
    const { result } = renderHook(() => useCodeGraph());

    const answer = await result.current.expandFile(
      "proj-a",
      "src/my file#1.rs",
    );

    expect(answer).toEqual(graph);
    expect(fetchMock).toHaveBeenCalledExactlyOnceWith(
      "/api/code-index/graph/file/src/my%20file%231.rs?project_id=proj-a",
    );
  });
});
