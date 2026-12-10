/**
 * First-run onboarding in a browser, with the Tauri backend replaced by
 * tests/support/tauriMock.ts (simulated: no real download, hotkey or model).
 */
import { test, expect, type Page } from "@playwright/test";
import {
  calls,
  catalogModels,
  emitEvent,
  installTauriMock,
} from "./support/tauriMock";

test.use({ locale: "zh-CN" });

const recommended = catalogModels().find((m) => m.overlay.recommended)!.info;

/** Welcome, then the model screen. */
const toModelScreen = async (page: Page) => {
  await page.goto("/");
  await page.getByRole("button", { name: "继续" }).click();
  await expect(
    page.getByRole("heading", { name: "选择语音模型" }),
  ).toBeVisible();
};

/** Download the preselected model; onboarding moves on to the demo. */
const downloadPreselected = async (page: Page) => {
  await page.getByRole("button", { name: /^下载（/ }).click();
  await expect(
    page.getByRole("heading", { name: "一个快捷键，在任何应用中开口就写" }),
  ).toBeVisible();
};

test("onboarding_preselects_recommended_model", async ({ page }) => {
  await installTauriMock(page, { downloads: "hang" });
  await toModelScreen(page);

  // Exactly one model is selected, and it is the overlay's recommended one,
  // shown with its license and credit before anything is downloaded.
  const checked = page.locator('[role="radio"][aria-checked="true"]');
  await expect(checked).toHaveCount(1);
  await expect(checked).toContainText(recommended.name);
  await expect(page.getByText(/^许可：/)).toBeVisible();
  await expect(page.getByText(/^署名：/)).toBeVisible();
  expect(await calls(page, "download_model")).toEqual([]);

  await downloadPreselected(page);
  expect(await calls(page, "download_model")).toEqual([
    { modelId: recommended.id },
  ]);
});

test("download_cancel_resets", async ({ page }) => {
  await installTauriMock(page, { downloads: "hang" });
  await toModelScreen(page);
  await downloadPreselected(page);

  const status = page.getByRole("status").and(page.locator(":not(.sr-only)"));
  await emitEvent(page, "model-download-progress", {
    model_id: recommended.id,
    downloaded: 50 * 1024 * 1024,
    total: 100 * 1024 * 1024,
    percentage: 50,
    bytes_per_sec: null,
  });
  await expect(status).toHaveText(`正在下载 ${recommended.name}`);
  await expect(page.getByText(/50(\.0)? MB \/ 100(\.0)? MB/)).toBeVisible();
  await expect(page.getByRole("button", { name: "亲自试试" })).toBeDisabled();

  await page.getByTestId("download-cancel").click();
  expect(await calls(page, "cancel_download")).toEqual([
    { modelId: recommended.id },
  ]);
  // Progress is gone; the download reads as stopped and can be retried.
  await expect(status).toHaveText(`${recommended.name}已停止下载`);
  await expect(page.getByText(/MB \/ /)).toHaveCount(0);
  await expect(page.getByTestId("download-cancel")).toHaveCount(0);

  await page.getByRole("button", { name: "重试下载" }).click();
  expect(await calls(page, "download_model")).toHaveLength(2);
  await expect(status).toHaveText(`正在下载 ${recommended.name}`);
});

test("checksum_fail_offers_retry", async ({ page }) => {
  await installTauriMock(page, { downloads: "checksum" });
  await toModelScreen(page);
  await downloadPreselected(page);

  await expect(
    page.getByRole("status").and(page.locator(":not(.sr-only)")),
  ).toHaveText("校验失败，请重新下载");
  await expect(page.getByRole("button", { name: "亲自试试" })).toHaveCount(0);
  const retry = page.getByRole("button", { name: "重试下载" });
  await expect(retry).toBeVisible();

  await retry.click();
  const downloads = await calls(page, "download_model");
  expect(downloads).toEqual([
    { modelId: recommended.id },
    { modelId: recommended.id },
  ]);
});

test("push_to_talk_onboarding_teaches_hold_only", async ({ page }) => {
  await installTauriMock(page, { downloads: "hang" });
  await toModelScreen(page);
  await downloadPreselected(page);

  await expect(page.getByText("按住快捷键并说话。")).toBeVisible();
  // The tap lesson ("press again") is not in the page at all.
  await expect(page.getByText("轻按快捷键并说话。")).toHaveCount(0);
  await expect(page.getByText("再按一次，文字就出现了。")).toHaveCount(0);
});

test("altgr_hint_switches_to_f9", async ({ page }) => {
  await installTauriMock(page, { downloads: "hang" });
  await toModelScreen(page);
  await downloadPreselected(page);

  const hint = page.getByTestId("altgr-hint");
  await expect(hint).toContainText("需要 AltGr 输入字符的布局请改用 F9");
  await hint.getByRole("button", { name: "改用 F9" }).click();
  expect(await calls(page, "change_binding")).toEqual([
    { id: "transcribe", binding: "f9" },
  ]);
  // Once switched away from right Alt, the hint goes.
  await expect(hint).toHaveCount(0);
});
