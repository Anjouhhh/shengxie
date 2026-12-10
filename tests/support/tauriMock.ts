/**
 * A stand-in for the Tauri backend, so the real frontend can run in a plain
 * browser under Playwright. Only what onboarding uses is modelled; anything
 * else resolves to null. Model data comes from the bundled catalog and the
 * Shengxie overlay, so no model id is written in the tests.
 */
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import type { Page } from "@playwright/test";

const root = join(fileURLToPath(new URL(".", import.meta.url)), "..", "..");
const readJson = (path: string) =>
  JSON.parse(readFileSync(join(root, path), "utf8"));

interface OverlayEntry {
  id: string;
  rank: number;
  recommended: boolean;
}
interface CatalogEntry {
  id: string;
  name: string;
  description: string;
  repository: string;
  revision: string;
  quant: string;
  languages: string[];
  files: Record<string, { filename: string; size: number }>;
  capabilities: { streaming: boolean; translate: boolean };
}

/**
 * The models the backend would list, in overlay rank order: `info` is the
 * `ModelInfo` the app receives, `overlay` the Shengxie overlay entry.
 */
export const catalogModels = () => {
  const overlay: { models: OverlayEntry[] } = readJson(
    "src-tauri/src/catalog/shengxie.json",
  );
  const catalog: { models: CatalogEntry[] } = readJson(
    "src-tauri/src/catalog/catalog.json",
  );
  return [...overlay.models]
    .sort((a, b) => a.rank - b.rank)
    .map((entry) => {
      const m = catalog.models.find((c) => c.id === entry.id)!;
      const file = m.files[m.quant];
      const info = {
        id: `${m.repository}/${file.filename}`,
        name: m.name,
        description: m.description,
        filename: file.filename,
        source: {
          HuggingFace: { repo_id: m.repository, revision: m.revision },
        },
        size_mb: Math.round(file.size / (1024 * 1024)),
        is_downloaded: false,
        is_downloading: false,
        partial_size: 0,
        accuracy_score: 0.5,
        speed_score: 0.5,
        supports_translation: m.capabilities.translate,
        is_recommended: entry.recommended,
        supported_languages: m.languages,
        supports_language_selection: true,
        is_custom: false,
        supports_streaming: m.capabilities.streaming,
        supports_language_detection: false,
      };
      return { info, overlay: entry };
    });
};

export type MockModel = ReturnType<typeof catalogModels>[number];

/** Settings a fresh Shengxie install starts with (only what the UI reads). */
const firstRunSettings = {
  bindings: {
    transcribe: {
      id: "transcribe",
      name: "Transcribe",
      description: "",
      default_binding: "alt_right",
      current_binding: "alt_right",
    },
    cancel: {
      id: "cancel",
      name: "Cancel",
      description: "",
      default_binding: "escape",
      current_binding: "escape",
    },
  },
  shortcut_activation: "push_to_talk",
  hold_threshold_ms: 300,
  app_language: "zh",
  spoken_languages: ["zh", "en"],
  selected_language: "auto",
  selected_model: "",
  onboarding_completed: false,
  update_checks_enabled: false,
  chinese_script: "simplified",
  audio_feedback: false,
  always_on_microphone: false,
  lazy_stream_close: false,
  debug_mode: false,
};

/**
 * Install the mock before the app loads. `downloads` controls what
 * `download_model` does: "hang" keeps it running until cancelled,
 * "checksum" fails it the way a SHA-256 mismatch does.
 */
export const installTauriMock = async (
  page: Page,
  opts: { downloads: "hang" | "checksum" },
) => {
  await page.addInitScript(
    ({ models, settings, downloads }) => {
      const clone = <T>(v: T): T => JSON.parse(JSON.stringify(v));
      type Args = Record<string, unknown>;
      const w = window as unknown as Record<string, unknown>;
      const log: { cmd: string; args: Args }[] = [];
      const callbacks = new Map<number, (data: unknown) => void>();
      const listeners = new Map<string, number[]>();
      const state = {
        models: clone(models),
        settings: clone(settings),
        unhandled: [] as string[],
        pending: new Map<string, (r: unknown) => void>(),
      };
      let nextId = 1;
      const emit = (event: string, payload: unknown) => {
        for (const id of listeners.get(event) ?? [])
          callbacks.get(id)?.({ event, id, payload });
      };
      const commands: Record<string, (a: Args) => unknown> = {
        get_app_settings: () => state.settings,
        get_default_settings: () => clone(settings),
        get_available_models: () => state.models,
        get_current_model: () => state.settings.selected_model,
        get_retired_models: () => [],
        get_active_notices: () => [],
        check_custom_sounds: () => ({ start: false, stop: false }),
        is_update_checks_locked: () => true,
        get_windows_microphone_permission_status: () => ({
          supported: true,
          overall_access: "allowed",
        }),
        get_available_microphones: () => [],
        get_available_output_devices: () => [],
        get_machine_tier: () => "mid",
        change_binding: (a) => {
          const id = a.id as string;
          const b = (state.settings.bindings as Record<string, Args>)[id];
          b.current_binding = a.binding as string;
          return { success: true, binding: b, error: null };
        },
        download_model: (a) => {
          const id = a.modelId as string;
          if (downloads === "checksum") {
            // As the backend does: verify, delete the bad file, report it.
            // Message from verify_sha256 (download.rs), after a mirror fallback.
            emit("model-verification-started", id);
            const error =
              `Download failed from Hugging Face (stalled) and 1 mirror(s); ` +
              `last mirror error: Download verification failed for model ${id}: ` +
              `file is corrupt. Please retry.`;
            emit("model-download-failed", { model_id: id, error });
            return Promise.reject(error);
          }
          return new Promise((_resolve, reject) =>
            state.pending.set(id, () => reject("Download cancelled")),
          );
        },
        cancel_download: (a) => {
          const id = a.modelId as string;
          state.pending.get(id)?.(null);
          state.pending.delete(id);
          return null;
        },
      };
      w.__TAURI_OS_PLUGIN_INTERNALS__ = {
        platform: "windows",
        os_type: "windows",
        family: "windows",
        arch: "x86_64",
        version: "10.0.26100",
        eol: "\r\n",
        exe_extension: "exe",
      };
      w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
        unregisterListener: (_event: string, id: number) =>
          callbacks.delete(id),
      };
      w.__TAURI_INTERNALS__ = {
        metadata: {
          currentWindow: { label: "main" },
          currentWebview: { windowLabel: "main", label: "main" },
        },
        transformCallback: (cb: (d: unknown) => void, once = false) => {
          const id = nextId++;
          callbacks.set(id, (d) => {
            if (once) callbacks.delete(id);
            cb(d);
          });
          return id;
        },
        unregisterCallback: (id: number) => callbacks.delete(id),
        convertFileSrc: (p: string) => p,
        invoke: async (cmd: string, args: Args = {}) => {
          log.push({ cmd, args });
          if (cmd === "plugin:event|listen") {
            const event = args.event as string;
            listeners.set(event, [
              ...(listeners.get(event) ?? []),
              args.handler as number,
            ]);
            return args.handler;
          }
          if (cmd.startsWith("plugin:event|")) return null;
          const handler = commands[cmd];
          if (handler) return handler(args);
          // Not modelled: resolves to null, and is listed for the tests.
          state.unhandled.push(cmd);
          return null;
        },
      };
      w.__shengxieMock = { log, emit, state };
    },
    {
      models: catalogModels().map((m) => m.info),
      settings: firstRunSettings,
      ...opts,
    },
  );
};

/** Commands the app invoked so far, in order. */
export const invoked = (page: Page) =>
  page.evaluate(() =>
    (
      (window as unknown as Record<string, unknown>).__shengxieMock as {
        log: { cmd: string; args: Record<string, unknown> }[];
      }
    ).log.map((e) => e),
  );

/** Calls of one command, with their arguments. */
export const calls = async (page: Page, cmd: string) =>
  (await invoked(page)).filter((e) => e.cmd === cmd).map((e) => e.args);

/** Deliver a backend event to the app's listeners. */
export const emitEvent = (page: Page, event: string, payload: unknown) =>
  page.evaluate(
    ([event, payload]) =>
      (
        (window as unknown as Record<string, unknown>).__shengxieMock as {
          emit: (event: string, payload: unknown) => void;
        }
      ).emit(event as string, payload),
    [event, payload] as const,
  );
