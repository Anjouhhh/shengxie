import { useModelStore } from "@/stores/modelStore";
import { useModelCatalog } from "@/hooks/useModelCatalog";
import type { CatalogModel } from "@/lib/models/catalog";
import {
  downloadStateOf,
  type DownloadState,
} from "@/lib/models/downloadState";
import { useOnboardingStore } from "./onboardingStore";

export type { DownloadState };

/** Onboarding's latest download attempt; older ones settle silently. */
let onboardingAttempt = 0;

/** The shared model catalog, plus onboarding's downloads (which can fail). */
export const useOnboardingModels = (languages: string[]) => {
  // Grades need a language; Welcome never continues without one.
  const models = useModelCatalog(languages.length ? languages : ["en"]);
  const sources = {
    models: useModelStore((s) => s.models),
    downloadingModels: useModelStore((s) => s.downloadingModels),
    verifyingModels: useModelStore((s) => s.verifyingModels),
    downloadProgress: useModelStore((s) => s.downloadProgress),
  };
  const checksumFailed = useModelStore((s) => s.checksumFailedModels);
  const download = useModelStore((s) => s.downloadModel);
  const failedId = useOnboardingStore((s) =>
    s.downloadFailed ? s.downloadId : null,
  );

  const downloadState = (model: CatalogModel | undefined): DownloadState => {
    const info = model && models.infoFor(model);
    if (!info) return { state: "none" };
    const s = downloadStateOf(sources, info.id);
    if (s.state !== "none" || model.id !== failedId) return s;
    return checksumFailed[info.id]
      ? { state: "failed", reason: "checksum" }
      : { state: "failed" };
  };

  /** Download a model; if it stops while it's still the pick, say so. */
  const startDownload = (model: CatalogModel) => {
    const info = models.infoFor(model);
    if (!info) return;
    useOnboardingStore.getState().set({ downloadFailed: false });
    const attempt = ++onboardingAttempt;
    download(info.id).then((ok) => {
      const onboarding = useOnboardingStore.getState();
      const done = useModelStore
        .getState()
        .models.some((m) => m.id === info.id && m.is_downloaded);
      // A cancelled attempt settling after a retry must not mark it failed.
      if (
        !ok &&
        !done &&
        attempt === onboardingAttempt &&
        onboarding.downloadId === model.id
      )
        onboarding.set({ downloadFailed: true });
    });
  };

  /** Stop a download in progress; Retry (or picking it again) restarts it. */
  const cancelDownload = (model: CatalogModel) => {
    const info = models.infoFor(model);
    if (!info) return;
    void useModelStore
      .getState()
      .cancelDownload(info.id)
      .then((cancelled) => {
        const onboarding = useOnboardingStore.getState();
        // Unless a retry already started it again.
        const restarted = info.id in useModelStore.getState().downloadingModels;
        if (cancelled && !restarted && onboarding.downloadId === model.id)
          onboarding.set({ downloadFailed: true });
      });
  };

  return { ...models, downloadState, startDownload, cancelDownload };
};
