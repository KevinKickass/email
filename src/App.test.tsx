// @vitest-environment jsdom
import {
  act,
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { PreferencesProvider } from "./preferences";
import { emptyAccount, type Draft, type Submission } from "./model";
import App from "./App";
const mocks = vi.hoisted(() => ({
  invoke: vi.fn(),
  destroy: vi.fn(),
  close: undefined as
    undefined | ((event: { preventDefault: () => void }) => Promise<void>),
}));
vi.mock("@tauri-apps/api/core", () => ({
  isTauri: () => true,
  invoke: mocks.invoke,
}));
vi.mock("@tauri-apps/api/window", () => ({
  getCurrentWindow: () => ({
    destroy: mocks.destroy,
    onCloseRequested: async (fn: typeof mocks.close) => {
      mocks.close = fn;
      return () => undefined;
    },
  }),
}));
vi.mock("@tauri-apps/plugin-updater", () => ({ check: vi.fn() }));
vi.mock("@tauri-apps/plugin-process", () => ({ relaunch: vi.fn() }));
const account = {
  ...emptyAccount,
  email: "user@example.org",
  imapHost: "imap.example.org",
  username: "user",
  rememberPassword: false,
};
const savedDraft: Draft = {
  id: "7e9a2992-3552-4704-bde0-de4330d6b8e9",
  revision: 2,
  to: "a@example.org",
  subject: "Recovered draft",
  body: "Saved body",
};
function mount() {
  render(
    <PreferencesProvider>
      <App />
    </PreferencesProvider>,
  );
}
beforeEach(() => {
  mocks.destroy.mockReset().mockResolvedValue(undefined);
  mocks.invoke.mockReset().mockImplementation(async (command: string) => {
    if (command === "load_settings")
      return { language: "en", autoUpdate: false };
    if (command === "load_startup")
      return {
        account,
        folders: [
          { name: "INBOX", label: "INBOX", selectable: true },
          { name: "Sent", label: "Sent", selectable: true, role: "sent" },
        ],
        snapshot: {
          messages: [
            {
              uid: 1,
              subject: "Cached email",
              from: "a@example.org",
              to: account.email,
              date: new Date().toISOString(),
              unread: true,
              flagged: false,
              size: 10,
            },
          ],
          uidValidity: 7,
          offline: true,
        },
      };
    if (command === "local_work") return [[savedDraft], []];
    return undefined;
  });
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});
describe("offline drafts and delivery", () => {
  it("opens a reply-all draft from the toolbar", async () => {
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "read_message"
        ? Promise.resolve({
            uid: 1,
            from: "a@example.org",
            replyTo: "reply@example.org",
            to: account.email + ", other@example.org",
            cc: "cc@example.org",
            subject: "Cached email",
            body: "Text",
          })
        : original(command, args),
    );
    mount();
    fireEvent.click(await screen.findByText("Cached email"));
    await waitFor(() =>
      expect(
        (
          screen.getAllByRole("button", {
            name: "Reply all",
          })[0] as HTMLButtonElement
        ).disabled,
      ).toBe(false),
    );
    fireEvent.click(screen.getAllByRole("button", { name: "Reply all" })[0]);
    expect(
      (screen.getByRole("textbox", { name: "To" }) as HTMLInputElement).value,
    ).toBe("reply@example.org, other@example.org, cc@example.org");
    expect(
      (screen.getByRole("textbox", { name: "Subject" }) as HTMLInputElement)
        .value,
    ).toBe("Re: Cached email");
    const to = screen.getByRole("textbox", { name: "To" }) as HTMLInputElement;
    fireEvent.change(to, {
      target: { value: "one@example.org; two@example.org: three@example.org" },
    });
    expect(to.value).toBe(
      "one@example.org; two@example.org: three@example.org",
    );
    expect(to.checkValidity()).toBe(true);
  });

  it("opens cached mail without forcing setup or accessing credentials", async () => {
    mount();
    await screen.findByText("Cached email");
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(mocks.invoke.mock.calls.map(([command]) => command)).not.toContain(
      "list_messages",
    );
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Recovered draft");
    fireEvent.click(screen.getByRole("button", { name: "Continue editing" }));
    expect(
      (
        screen.getByRole("textbox", {
          name: "Message body",
        }) as HTMLTextAreaElement
      ).value,
    ).toBe("Saved body");
    expect(
      (screen.getByRole("combobox", { name: "Sent copy" }) as HTMLSelectElement)
        .value,
    ).toBe("Sent");
  });
  it("keeps the window open if saving fails and waits for the newest edit before closing", async () => {
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Recovered draft");
    fireEvent.click(screen.getByRole("button", { name: "Continue editing" }));
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "save_draft"
        ? Promise.reject("disk full")
        : original(command, args),
    );
    const event = { preventDefault: vi.fn() };
    await act(async () => {
      await mocks.close!(event);
    });
    expect(event.preventDefault).toHaveBeenCalled();
    expect(mocks.destroy).not.toHaveBeenCalled();
    let release!: () => void;
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    let saves = 0;
    mocks.invoke.mockImplementation((command, args) =>
      command === "save_draft"
        ? ++saves === 1
          ? pending
          : Promise.resolve()
        : original(command, args),
    );
    let closing!: Promise<void>;
    await act(async () => {
      closing = mocks.close!(event);
    });
    fireEvent.change(screen.getByRole("textbox", { name: "Message body" }), {
      target: { value: "newest edit" },
    });
    await act(async () => {
      release();
      await closing;
    });
    expect(mocks.destroy).toHaveBeenCalledOnce();
    const calls = mocks.invoke.mock.calls.filter(
      ([command]) => command === "save_draft",
    );
    expect(calls.at(-1)?.[1].draft.body).toBe("newest edit");
  });
  it("retrying a Sent copy uses the existing submission and offers no SMTP resend", async () => {
    const entry: Submission = {
      draft: savedDraft,
      status: "copy_pending",
      sentFolder: "Sent",
      detail: "offline",
    };
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "local_work"
        ? Promise.resolve([[], [entry]])
        : original(command, args),
    );
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Sent · IMAP copy pending");
    expect(
      screen.queryByRole("button", { name: "Open as a new draft" }),
    ).toBeNull();
    fireEvent.click(
      screen.getByRole("button", { name: "Check Sent copy again" }),
    );
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        "send_message",
        expect.objectContaining({ draft: savedDraft, sentFolder: "Sent" }),
      ),
    );
  });
  it("automatically saves edited drafts with their account and next revision", async () => {
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Recovered draft");
    fireEvent.click(screen.getByRole("button", { name: "Continue editing" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Message body" }), {
      target: { value: "Autosaved content" },
    });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("save_draft", {
        accountId: JSON.stringify([
          account.imapHost,
          account.imapPort,
          account.username,
        ]),
        draft: { ...savedDraft, revision: 3, body: "Autosaved content" },
      }),
    );
  });
  it("restores a manually chosen Sent folder with the draft", async () => {
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "local_work"
        ? Promise.resolve([[{ ...savedDraft, sentFolder: "INBOX" }], []])
        : original(command, args),
    );
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Recovered draft");
    fireEvent.click(screen.getByRole("button", { name: "Continue editing" }));
    expect(
      (screen.getByRole("combobox", { name: "Sent copy" }) as HTMLSelectElement)
        .value,
    ).toBe("INBOX");
    fireEvent.change(screen.getByRole("combobox", { name: "Sent copy" }), {
      target: { value: "Sent" },
    });
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        "save_draft",
        expect.objectContaining({
          draft: { ...savedDraft, revision: 3, sentFolder: "Sent" },
        }),
      ),
    );
  });
  it("clears cached selections and rejects late bodies when startup reconnect replaces UIDs", async () => {
    const original = mocks.invoke.getMockImplementation()!;
    let finishSync!: (value: unknown) => void;
    let finishBody!: (value: unknown) => void;
    const syncing = new Promise((resolve) => {
      finishSync = resolve;
    });
    const reading = new Promise((resolve) => {
      finishBody = resolve;
    });
    const cached = {
      uid: 1,
      subject: "Cached email",
      from: "a@example.org",
      to: account.email,
      date: new Date().toISOString(),
      unread: true,
      flagged: false,
      size: 10,
    };
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "load_startup") {
        const saved = await original(command, args);
        return { ...saved, account: { ...account, rememberPassword: true } };
      }
      if (command === "list_folders")
        return [{ name: "INBOX", label: "INBOX", selectable: true }];
      if (command === "list_messages") return syncing;
      if (command === "read_message") return reading;
      return original(command, args);
    });
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(screen.getByRole("button", { name: /Cached email/ }));
    await act(async () => {
      finishSync({
        messages: [{ ...cached, subject: "Replacement message" }],
        uidValidity: 8,
        offline: false,
      });
    });
    await screen.findByText("Replacement message");
    await act(async () => {
      finishBody({ ...cached, body: "Stale cached body" });
    });
    expect(screen.queryByText("Stale cached body")).toBeNull();
    expect(
      (
        screen.getByRole("combobox", {
          name: "Move to folder",
        }) as HTMLSelectElement
      ).disabled,
    ).toBe(true);
  });
});

describe("attachments", () => {
  async function openDraft() {
    mount();
    await screen.findByText("Cached email");
    fireEvent.click(
      screen.getByRole("button", { name: "Local drafts & delivery" }),
    );
    await screen.findByText("Recovered draft");
    fireEvent.click(screen.getByRole("button", { name: "Continue editing" }));
  }
  const file = {
    id: "ea79ae4b-edb9-48ea-a7ee-23a4391d429d",
    name: "report.pdf",
    size: 2048,
  };
  it("flushes the latest edit before importing, blocks closing, and autosaves removal", async () => {
    await openDraft();
    const original = mocks.invoke.getMockImplementation()!;
    let finish!: (draft: Draft) => void;
    const pending = new Promise<Draft>((resolve) => {
      finish = resolve;
    });
    mocks.invoke.mockImplementation((command, args) =>
      command === "pick_attachments" ? pending : original(command, args),
    );
    fireEvent.change(screen.getByRole("textbox", { name: "Message body" }), {
      target: { value: "Latest text" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        "pick_attachments",
        expect.anything(),
      ),
    );
    const calls = mocks.invoke.mock.calls;
    const pickIndex = calls.findIndex(
      ([command]) => command === "pick_attachments",
    );
    expect(calls[pickIndex - 1][0]).toBe("save_draft");
    const submitted = calls[pickIndex][1].draft as Draft;
    expect(submitted.body).toBe("Latest text");
    expect(
      (
        screen.getByRole("textbox", {
          name: "Message body",
        }) as HTMLTextAreaElement
      ).disabled,
    ).toBe(true);
    const event = { preventDefault: vi.fn() };
    await act(async () => {
      await mocks.close!(event);
    });
    expect(event.preventDefault).toHaveBeenCalled();
    expect(mocks.destroy).not.toHaveBeenCalled();
    await act(async () => {
      finish({
        ...submitted,
        revision: submitted.revision + 1,
        attachments: [file],
      });
    });
    await screen.findByText("report.pdf");
    fireEvent.click(screen.getByRole("button", { name: "Remove report.pdf" }));
    await waitFor(
      () =>
        expect(mocks.invoke).toHaveBeenCalledWith(
          "save_draft",
          expect.objectContaining({
            draft: expect.objectContaining({
              revision: submitted.revision + 2,
              attachments: [],
            }),
          }),
        ),
      { timeout: 2000 },
    );
    expect(screen.queryByText("report.pdf")).toBeNull();
  });
  it("recovers an import committed before its IPC response was lost", async () => {
    await openDraft();
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "pick_attachments"
        ? Promise.reject("response lost")
        : command === "local_work"
          ? Promise.resolve([
              [
                {
                  ...savedDraft,
                  revision: savedDraft.revision + 1,
                  attachments: [file],
                },
              ],
              [],
            ])
          : original(command, args),
    );
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    await screen.findByRole("button", { name: "Remove report.pdf" });
    fireEvent.change(screen.getByRole("textbox", { name: "Message body" }), {
      target: { value: "Edit after recovery" },
    });
    await waitFor(
      () =>
        expect(mocks.invoke).toHaveBeenCalledWith(
          "save_draft",
          expect.objectContaining({
            draft: expect.objectContaining({
              revision: savedDraft.revision + 2,
              attachments: [file],
              body: "Edit after recovery",
            }),
          }),
        ),
      { timeout: 2000 },
    );
  });
  it("keeps attachments and text when a picker is cancelled or import fails", async () => {
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "local_work"
        ? Promise.resolve([[{ ...savedDraft, attachments: [file] }], []])
        : command === "pick_attachments"
          ? Promise.resolve(null)
          : original(command, args),
    );
    await openDraft();
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    await waitFor(() =>
      expect(
        (
          screen.getByRole("button", {
            name: "Attach files",
          }) as HTMLButtonElement
        ).disabled,
      ).toBe(false),
    );
    expect(screen.getByText("report.pdf")).toBeTruthy();
    mocks.invoke.mockImplementation((command, args) =>
      command === "pick_attachments"
        ? Promise.reject("disk full")
        : original(command, args),
    );
    fireEvent.click(screen.getByRole("button", { name: "Attach files" }));
    expect((await screen.findAllByText("disk full")).length).toBeGreaterThan(0);
    expect(screen.getByText("report.pdf")).toBeTruthy();
    expect(
      (
        screen.getByRole("textbox", {
          name: "Message body",
        }) as HTMLTextAreaElement
      ).value,
    ).toBe("Saved body");
  });
  it("binds saving and forwarding to the opened message and keeps attachment references", async () => {
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) => {
      if (command === "read_message")
        return Promise.resolve({
          uid: 1,
          from: "a@example.org",
          replyTo: "a@example.org",
          to: account.email,
          subject: "Cached email",
          date: new Date().toISOString(),
          body: "Mail body",
          attachments: ["report.pdf"],
          attachmentSizes: [2048],
        });
      if (command === "save_attachment") return Promise.resolve(true);
      if (command === "forward_attachments")
        return Promise.resolve({
          ...args.draft,
          revision: 1,
          attachments: [file],
        });
      return original(command, args);
    });
    mount();
    fireEvent.click(await screen.findByText("Cached email"));
    fireEvent.click(await screen.findByRole("button", { name: /report\.pdf/ }));
    await screen.findByText("Attachment saved.");
    expect(mocks.invoke).toHaveBeenCalledWith(
      "save_attachment",
      expect.objectContaining({
        location: {
          accountId: JSON.stringify([
            account.imapHost,
            account.imapPort,
            account.username,
          ]),
          folder: "INBOX",
          uid: 1,
          uidValidity: 7,
          index: 0,
          name: "report.pdf",
        },
      }),
    );
    fireEvent.click(screen.getAllByRole("button", { name: "Forward" })[0]);
    await screen.findByRole("button", { name: "Remove report.pdf" });
    expect(mocks.invoke).toHaveBeenCalledWith(
      "forward_attachments",
      expect.objectContaining({
        folder: "INBOX",
        uid: 1,
        uidValidity: 7,
        draft: expect.objectContaining({ subject: "Fwd: Cached email" }),
      }),
    );
    fireEvent.change(screen.getByRole("textbox", { name: "To" }), {
      target: { value: "recipient@example.org" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith(
        "send_message",
        expect.objectContaining({
          draft: expect.objectContaining({ attachments: [file] }),
        }),
      ),
    );
  });
});

describe("HTML mail replies", () => {
  it.each(["Reply", "Forward"])(
    "uses the converted text for %s without copying markup or sending automatically",
    async (action) => {
      const original = mocks.invoke.getMockImplementation()!;
      mocks.invoke.mockImplementation(async (command, args) => {
        if (command === "read_message")
          return {
            uid: 1,
            from: "a@example.org",
            replyTo: "a@example.org",
            to: account.email,
            subject: "Cached email",
            date: new Date().toISOString(),
            bodyVersion: 2,
            html: "<h2>HTML-only message</h2><p>Original content</p>",
            body: "HTML-only message\nOriginal content\nhttps://example.org/",
            attachments: [],
            links: ["https://example.org/"],
          };
        if (command === "forward_attachments")
          return { ...args.draft, revision: 1, attachments: [] };
        return original(command, args);
      });
      mount();
      fireEvent.click(await screen.findByText("Cached email"));
      await screen.findByTitle("Formatted message content");
      fireEvent.click(screen.getAllByRole("button", { name: action })[0]);
      const body = (await screen.findByRole("textbox", {
        name: "Message body",
      })) as HTMLTextAreaElement;
      expect(body.value).toContain("Original content\nhttps://example.org/");
      expect(body.value).not.toContain("<h2>");
      expect(mocks.invoke.mock.calls.map(([cmd]) => cmd)).not.toContain(
        "send_message",
      );
    },
  );
});

describe("numbered color tags", () => {
  async function openOnlineMail() {
    const original = mocks.invoke.getMockImplementation()!;
    let tags: number[] = [];
    mocks.invoke.mockImplementation(async (command, args) => {
      if (command === "list_folders")
        return (await original("load_startup")).folders;
      if (command === "list_messages") {
        const startup = await original("load_startup");
        return {
          ...startup.snapshot,
          offline: false,
          messages: startup.snapshot.messages.map((mail: object) => ({
            ...mail,
            tags,
          })),
        };
      }
      if (command === "read_message") {
        const startup = await original("load_startup");
        return { ...startup.snapshot.messages[0], tags, body: "Message body" };
      }
      if (command === "set_message_tag") {
        tags =
          args.tag === 0
            ? []
            : args.value
              ? [...tags, args.tag].sort()
              : tags.filter((id) => id !== args.tag);
        return tags;
      }
      return original(command, args);
    });
    // Flush startup state and passive effects before sending a one-shot shortcut.
    // Finding cached text alone can resolve before the keyboard handler is updated.
    await act(async () => {
      mount();
    });
    await screen.findByText("Cached email");
    fireEvent.keyDown(window, { key: "F5" });
    await waitFor(() =>
      expect(screen.queryAllByText("Cached email").length).toBe(1),
    );
    await waitFor(() =>
      expect(mocks.invoke).toHaveBeenCalledWith("list_messages", {
        folder: "INBOX",
      }),
    );
    fireEvent.click(screen.getByRole("button", { name: /Cached email/ }));
    await screen.findByText("Message body");
    return screen.getByRole("button", { name: /Cached email/ });
  }

  it("toggles all four colors, keeps them on refresh, and clears them with 0", async () => {
    let row = await openOnlineMail();
    for (const tag of [1, 2, 3, 4]) {
      fireEvent.keyDown(row, { key: String(tag) });
      await waitFor(() =>
        expect(mocks.invoke).toHaveBeenCalledWith("set_message_tag", {
          accountId: JSON.stringify([
            account.imapHost,
            account.imapPort,
            account.username,
          ]),
          folder: "INBOX",
          uid: 1,
          uidValidity: 7,
          tag,
          value: true,
        }),
      );
      await waitFor(() =>
        expect(
          screen
            .getByRole("button", { name: new RegExp(`^${tag}:`) })
            .getAttribute("aria-pressed"),
        ).toBe("true"),
      );
    }
    expect(row.getAttribute("data-tag")).toBe("1");
    fireEvent.keyDown(row, { key: "1" });
    await waitFor(() => expect(row.getAttribute("data-tag")).toBe("2"));
    fireEvent.keyDown(window, { key: "F5" });
    await waitFor(() => expect(screen.queryByText("Message body")).toBeNull());
    row = await screen.findByRole("button", { name: /Cached email/ });
    expect(row.getAttribute("data-tag")).toBe("2");
    fireEvent.click(row);
    await screen.findByText("Message body");
    fireEvent.keyDown(row, { key: "0" });
    await waitFor(() => expect(row.getAttribute("data-tag")).toBeNull());
  });

  it("ignores typing, modifiers, repeat, hidden selections, and open dialogs", async () => {
    const row = await openOnlineMail();
    const search = screen.getByRole("textbox", { name: "Search this folder" });
    fireEvent.keyDown(search, { key: "1" });
    for (const modifier of [
      "ctrlKey",
      "metaKey",
      "altKey",
      "shiftKey",
      "repeat",
      "isComposing",
    ])
      fireEvent.keyDown(row, { key: "2", [modifier]: true });
    fireEvent.change(search, { target: { value: "no results" } });
    fireEvent.keyDown(window, { key: "3" });
    fireEvent.change(search, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Settings" }));
    fireEvent.keyDown(window, { key: "4" });
    expect(
      mocks.invoke.mock.calls.some(([cmd]) => cmd === "set_message_tag"),
    ).toBe(false);
  });

  it("leaves the existing color intact when saving fails", async () => {
    const row = await openOnlineMail();
    const original = mocks.invoke.getMockImplementation()!;
    mocks.invoke.mockImplementation((command, args) =>
      command === "set_message_tag"
        ? Promise.reject("Cannot save tag")
        : original(command, args),
    );
    fireEvent.click(screen.getByRole("button", { name: "1: Important (Red)" }));
    await screen.findByText("Cannot save tag");
    expect(row.getAttribute("data-tag")).toBeNull();
    expect(
      screen
        .getByRole("button", { name: "1: Important (Red)" })
        .getAttribute("aria-pressed"),
    ).toBe("false");
  });
});

describe("IMAP background updates", () => {
  it.each(["new mail", "uid reset", "offline"])(
    "handles %s without a manual refresh",
    async (scenario) => {
      const original = mocks.invoke.getMockImplementation()!;
      let notify!: (update: unknown) => void;
      mocks.invoke.mockImplementation(async (command, args) => {
        if (command === "watch_mailbox")
          return new Promise((resolve) => {
            notify = resolve;
          });
        if (command === "read_message") {
          const startup = await original("load_startup");
          return { ...startup.snapshot.messages[0], body: "Opened body" };
        }
        if (command === "list_messages") {
          const startup = await original("load_startup");
          return {
            ...startup.snapshot,
            offline: scenario === "offline",
            uidValidity: scenario === "uid reset" ? 8 : 7,
            messages: [
              {
                ...startup.snapshot.messages[0],
                uid: 2,
                subject: "New arrival",
              },
              ...startup.snapshot.messages,
            ],
          };
        }
        return original(command, args);
      });
      await act(async () => {
        mount();
      });
      fireEvent.click(await screen.findByText("Cached email"));
      await screen.findByText("Opened body");
      await act(async () => {
        notify({ changed: true, connected: true, retryAfterMs: 250 });
      });
      await waitFor(() =>
        expect(mocks.invoke).toHaveBeenCalledWith("list_messages", {
          folder: "INBOX",
        }),
      );
      if (scenario === "offline") {
        expect(screen.queryByText("New arrival")).toBeNull();
        expect(screen.getByText("Opened body")).toBeTruthy();
      } else {
        await screen.findByText("New arrival");
        if (scenario === "uid reset")
          expect(screen.queryByText("Opened body")).toBeNull();
        else {
          expect(screen.getByText("Opened body")).toBeTruthy();
          expect(screen.getByText("Connected")).toBeTruthy();
          expect(
            mocks.invoke.mock.calls.filter(([cmd]) => cmd === "read_message"),
          ).toHaveLength(1);
        }
      }
    },
  );
});
