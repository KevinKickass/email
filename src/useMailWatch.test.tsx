// @vitest-environment jsdom
import { act, cleanup, render } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { useMailWatch } from "./useMailWatch";
const invoke = vi.hoisted(() => vi.fn());
vi.mock("@tauri-apps/api/core", () => ({ invoke }));
function Harness({
  folder = "INBOX",
  refresh,
}: {
  folder?: string;
  refresh: () => Promise<boolean>;
}) {
  const connected = useMailWatch("account", folder, refresh);
  return <span>{connected ? "Connected" : "Offline"}</span>;
}
beforeEach(() => {
  vi.useFakeTimers();
  invoke.mockReset();
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});
it("waits for IDLE notifications and defers refresh while foreground work is busy", async () => {
  invoke
    .mockResolvedValueOnce({
      changed: true,
      connected: true,
      retryAfterMs: 250,
    })
    .mockImplementation(() => new Promise(() => {}));
  const refresh = vi.fn().mockResolvedValueOnce(false).mockResolvedValue(true);
  const view = render(<Harness refresh={refresh} />);
  await act(async () => {});
  expect(view.getByText("Connected")).toBeTruthy();
  expect(refresh).toHaveBeenCalledTimes(1);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(1000);
  });
  expect(refresh).toHaveBeenCalledTimes(2);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(250);
  });
  expect(invoke).toHaveBeenCalledTimes(2);
});
it("polls at the native fallback interval instead of spinning", async () => {
  invoke.mockResolvedValue({
    changed: true,
    connected: true,
    retryAfterMs: 60_000,
  });
  const refresh = vi.fn().mockResolvedValue(true);
  render(<Harness refresh={refresh} />);
  await act(async () => {});
  await act(async () => {
    await vi.advanceTimersByTimeAsync(59_999);
  });
  expect(refresh).toHaveBeenCalledTimes(1);
  await act(async () => {
    await vi.advanceTimersByTimeAsync(1);
  });
  expect(refresh).toHaveBeenCalledTimes(2);
});
it("marks disconnects and reconnects after 30 seconds", async () => {
  invoke
    .mockRejectedValueOnce(new Error("Disconnected"))
    .mockResolvedValue({ changed: true, connected: true, retryAfterMs: 250 });
  const refresh = vi.fn().mockResolvedValue(true);
  const view = render(<Harness refresh={refresh} />);
  await act(async () => {});
  expect(view.getByText("Offline")).toBeTruthy();
  await act(async () => {
    await vi.advanceTimersByTimeAsync(30_000);
  });
  expect(view.getByText("Connected")).toBeTruthy();
  expect(refresh).toHaveBeenCalledTimes(1);
});
it("ignores late notifications after folder changes and stops on unmount", async () => {
  let resolve!: (value: unknown) => void;
  invoke
    .mockImplementationOnce(
      () =>
        new Promise((done) => {
          resolve = done;
        }),
    )
    .mockImplementation(() => new Promise(() => {}));
  const refresh = vi.fn().mockResolvedValue(true);
  const view = render(<Harness refresh={refresh} />);
  view.rerender(<Harness folder="Archive" refresh={refresh} />);
  await act(async () => {
    resolve({ changed: true, connected: true, retryAfterMs: 250 });
  });
  expect(refresh).not.toHaveBeenCalled();
  view.unmount();
  await act(async () => {
    await vi.advanceTimersByTimeAsync(60_000);
  });
  expect(invoke).toHaveBeenCalledTimes(2);
});
