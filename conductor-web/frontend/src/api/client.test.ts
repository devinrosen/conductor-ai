import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { api } from "./client";

describe("api.rejectGate", () => {
  const fetchMock = vi.fn<typeof fetch>();

  beforeEach(() => {
    fetchMock.mockReset();
    fetchMock.mockResolvedValue(new Response(JSON.stringify({ status: "rejected" })));
    vi.stubGlobal("fetch", fetchMock);
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("sends the feedback", async () => {
    await api.rejectGate("r1", "note");
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/workflows/runs/r1/gate/reject",
      expect.objectContaining({ method: "POST", body: JSON.stringify({ feedback: "note" }) }),
    );
  });

  it("sends null when there is no feedback", async () => {
    await api.rejectGate("r1");
    expect(fetchMock).toHaveBeenCalledWith(
      "/api/workflows/runs/r1/gate/reject",
      expect.objectContaining({ method: "POST", body: JSON.stringify({ feedback: null }) }),
    );
  });
});
