import { expect, test } from "@playwright/test";
import {
  calls,
  emitEvent,
  installTauriMock,
  invoked,
} from "./support/tauriMock";

const openOverlay = async (page: import("@playwright/test").Page) => {
  await installTauriMock(page, { downloads: "hang" });
  await page.goto("/src/overlay/index.html");
  await page.waitForFunction(() =>
    (
      (window as unknown as Record<string, unknown>).__shengxieMock as {
        log: { cmd: string; args: Record<string, unknown> }[];
      }
    )?.log.some(
      (e) =>
        e.cmd === "plugin:event|listen" &&
        e.args.event === "model-state-changed",
    ),
  );
};

test.describe("RecordingOverlay owner gating", () => {
  test("drops late text, phase and ready from cancelled Live A after Live B is shown", async ({
    page,
  }) => {
    await openOverlay(page);

    const ownerA = { session: 1, sentence: 1 };
    const ownerB = { session: 2, sentence: 2 };

    // Live A shows and receives preview text.
    await emitEvent(page, "show-overlay", {
      state: "streaming",
      owner: ownerA,
    });
    await emitEvent(page, "stream-text-event", {
      owner: ownerA,
      committed: "OLD A:",
      tentative: "alpha",
    });
    await expect(page.locator(".committed")).toContainText("OLD A:");
    await expect(page.locator(".tentative")).toContainText("alpha");

    // Live A is cancelled, then independent Live B starts streaming.
    await emitEvent(page, "hide-overlay", null);
    await emitEvent(page, "show-overlay", {
      state: "streaming",
      owner: ownerB,
    });
    await expect(page.locator(".scard:not(.leaving)")).toBeVisible();
    await expect(page.locator(".committed")).toHaveText("");
    await expect(page.locator(".tentative")).toHaveText("");

    // Late A text, working/polishing phase, and recording-ready arrive after B is shown.
    await emitEvent(page, "stream-text-event", {
      owner: ownerA,
      committed: "OLD A:",
      tentative: "late",
    });
    await emitEvent(page, "stream-phase-event", {
      owner: ownerA,
      phase: "working",
      kind: "polishing",
    });
    await emitEvent(page, "recording-ready", ownerA);

    // B receives its own live text.
    await emitEvent(page, "stream-text-event", {
      owner: ownerB,
      committed: "NEW B:",
      tentative: "beta",
    });

    await expect(page.locator(".committed")).toContainText("NEW B:");
    await expect(page.locator(".tentative")).toContainText("beta");
    await expect(page.locator(".scard")).not.toContainText("OLD A:");
    await expect(page.locator(".scard")).not.toContainText("late");
    await expect(page.locator(".sspinner")).toHaveCount(0);
    await expect(page.locator(".sdot.arming")).toBeVisible();

    // B's own recording-ready transitions B to ready.
    await emitEvent(page, "recording-ready", ownerB);
    await expect(page.locator(".sdot.ready")).toBeVisible();

    // Clicking × cancels only B.
    await page.locator(".sx").click();
    expect(await calls(page, "cancel_sentence")).toEqual([{ sentence: 2 }]);
    expect(await invoked(page)).toBeTruthy();
  });

  test("cancel button sends the rendered sentence while a newer show awaits settings, without losing fast ready", async ({
    page,
  }) => {
    await openOverlay(page);

    const ownerA = { session: 1, sentence: 10 };
    const ownerB = { session: 2, sentence: 20 };

    // Compact A is on screen.
    await emitEvent(page, "show-overlay", {
      state: "transcribing",
      owner: ownerA,
    });
    await expect(page.locator(".scard.compact.cworking")).toBeVisible();

    // Gate get_app_settings so show-overlay(B) pauses mid-await.
    await page.evaluate(() => {
      const w = window as unknown as {
        __TAURI_INTERNALS__: {
          invoke: (
            cmd: string,
            args?: Record<string, unknown>,
          ) => Promise<unknown>;
        };
        __releaseSettings?: () => void;
      };
      const origInvoke = w.__TAURI_INTERNALS__.invoke;
      const gate = new Promise<void>((resolve) => {
        w.__releaseSettings = resolve;
      });
      let gated = false;
      w.__TAURI_INTERNALS__.invoke = async (cmd, args) => {
        if (cmd === "get_app_settings" && !gated) {
          gated = true;
          await gate;
        }
        return origInvoke(cmd, args);
      };
    });

    // B's show-overlay starts (awaits settings), and B's fast recording-ready arrives immediately.
    await emitEvent(page, "show-overlay", {
      state: "streaming",
      owner: ownerB,
    });
    await emitEvent(page, "recording-ready", ownerB);

    // While A is still rendered on screen, clicking × must still send A's ticket (10), not B's (20).
    await page.locator(".sx").click();
    expect(await calls(page, "cancel_sentence")).toEqual([{ sentence: 10 }]);

    // Release settings: B renders with its buffered fast ready intact, and × now sends B's ticket (20).
    await page.evaluate(() => {
      (
        window as unknown as { __releaseSettings?: () => void }
      ).__releaseSettings?.();
    });
    await expect(page.locator(".scard:not(.compact)")).toBeVisible();
    await expect(page.locator(".sdot.ready")).toBeVisible();

    await page.locator(".sx").click();
    expect(await calls(page, "cancel_sentence")).toEqual([
      { sentence: 10 },
      { sentence: 20 },
    ]);
  });
});
