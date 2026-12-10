/**
 * Pure onboarding rules: run with `bun src/lib/models/onboardingLogic.test.ts`
 * (bun run test:onboarding-logic). No model id is written here; ids come
 * from the bundled catalog.
 */
import { readFileSync } from "node:fs";
import { CURATED_ASR, withRecommendedPick } from "./catalog";
import { isChecksumFailure } from "./downloadState";
import { waysFor } from "../../components/onboarding/ways";

let failures = 0;
const check = (name: string, ok: boolean) => {
  if (!ok) {
    failures++;
    console.error(`FAIL ${name}`);
  }
};
const same = (a: unknown, b: unknown) =>
  JSON.stringify(a) === JSON.stringify(b);

// waysFor: push-to-talk (the default) teaches holding only.
check("default is hold only", same(waysFor(undefined), ["hold"]));
check("push_to_talk is hold only", same(waysFor("push_to_talk"), ["hold"]));
check("toggle is tap only", same(waysFor("toggle"), ["tap"]));
check(
  "hold_or_toggle teaches both",
  same(waysFor("hold_or_toggle"), ["hold", "tap"]),
);

// withRecommendedPick.
const [a, b, c] = CURATED_ASR;
check("catalog has three curated models", !!(a && b && c));
const ids = (picks: ReturnType<typeof withRecommendedPick>) =>
  picks.map((p) => `${p.role}:${p.model.id}`);
check(
  "no package picks still gives the recommended pick",
  same(ids(withRecommendedPick([], a)), [`pick:${a.id}`]),
);
check(
  "replaces the package's own main pick",
  same(
    ids(
      withRecommendedPick(
        [
          { model: b, role: "pick" },
          { model: c, role: "accurate" },
        ],
        a,
      ),
    ),
    [`pick:${a.id}`, `accurate:${c.id}`],
  ),
);
check(
  "a recommended model holding another role keeps only the main pick",
  same(
    ids(
      withRecommendedPick(
        [
          { model: b, role: "pick" },
          { model: a, role: "faster" },
        ],
        a,
      ),
    ),
    [`pick:${a.id}`],
  ),
);
check(
  "without a recommended model the picks are unchanged",
  same(ids(withRecommendedPick([{ model: b, role: "faster" }], undefined)), [
    `faster:${b.id}`,
  ]),
);

// isChecksumFailure matches the backend's actual message, also when wrapped.
const download = readFileSync(
  new URL("../../../src-tauri/src/managers/model/download.rs", import.meta.url),
  "utf8",
);
const marker = /CHECKSUM_FAILED: &str = "([^"]+)"/.exec(download)?.[1];
check("backend marker found", !!marker);
check(
  "backend mismatch message is recognised",
  isChecksumFailure(`${marker} for model x: file is corrupt. Please retry.`),
);
check(
  "wrapped after a mirror fallback",
  isChecksumFailure(
    `Download failed from Hugging Face (e) and 1 mirror(s); last mirror error: ${marker} for model x`,
  ),
);
check(
  "a stall is not a checksum failure",
  !isChecksumFailure("transfer stalled"),
);
check("no error", !isChecksumFailure(null));

if (failures) {
  console.error(`onboarding logic: ${failures} failure(s)`);
  process.exit(1);
}
console.log("onboarding logic: all assertions passed");
