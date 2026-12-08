import { beforeEach, expect, it, vi } from "vitest";
import { reviewInHaul, sendToHost } from "../src/native";

const send = vi.hoisted(() => vi.fn());
const cookies = vi.hoisted(() => vi.fn());
vi.mock("../src/api", () => ({
  IS_FIREFOX: false, PRIVATE_COOKIE_STORE: "private",
  ext: { runtime: { sendNativeMessage: send }, cookies: { getAll: cookies } },
}));
const add = { type: "add", url: "https://example.com/file", cookies: "session=test" } as const;
beforeEach(() => send.mockReset());

it("keeps the request in memory while the Flatpak launcher starts Haul", async () => {
  send.mockResolvedValueOnce({ ok: false, retry: true }).mockResolvedValueOnce({ ok: true });
  await expect(sendToHost(add)).resolves.toEqual({ ok: true });
  expect(send.mock.calls.map((call) => call[1])).toEqual([add, { ...add, waitForApp: true }]);
});

it("hands the selection over once, keeping each link's cookie store and filename", async () => {
  const a = "https://a.example.org/1";
  const b = "https://b.example.org/2";
  cookies.mockImplementation(({ url }) => Promise.resolve([{ name: "session", value: url === a ? "one" : "two" }]));
  send.mockResolvedValueOnce({ ok: false, retry: true }).mockResolvedValueOnce({ ok: true });
  const result = await reviewInHaul([{ url: a, cookieStoreId: "container", filename: "notes.pdf" }, { url: b, incognito: true }]);
  expect(result.ok).toBe(true);
  expect(cookies.mock.calls.map(c => c[0])).toEqual([{ url: a, storeId: "container" }, { url: b, storeId: "private" }]);
  const review = send.mock.calls[0]![1];
  expect(review).toMatchObject({ type: "review", links: [
    { url: a, cookies: "session=one", filename: "notes.pdf" }, { url: b, cookies: "session=two" },
  ] });
  expect(send.mock.calls.map(c => c[1])).toEqual([review, { ...review, waitForApp: true }]);
});

it("leaves the download in the browser when the deadline has passed", async () => {
  vi.useFakeTimers();
  try {
    let finish!: (reply: unknown) => void;
    send.mockImplementationOnce(() => new Promise((resolve) => { finish = resolve; }));
    const reply = sendToHost(add, 50);
    await vi.advanceTimersByTimeAsync(50);
    await expect(reply).resolves.toMatchObject({ ok: false });
    finish({ ok: false, retry: true });
    await vi.runAllTimersAsync();
    expect(send).toHaveBeenCalledTimes(1);
  } finally {
    vi.useRealTimers();
  }
});
