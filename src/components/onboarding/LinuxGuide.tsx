import React from "react";
import { Trans } from "react-i18next";

/**
 * Linux footer hint; shortcuts and pasting vary by desktop. Shengxie has no
 * hosted setup guide, so the `<guide>` span renders as plain text.
 */
export const LinuxGuide: React.FC<{
  i18nKey: "onboarding.linux.tryIt" | "onboarding.linux.done";
}> = ({ i18nKey }) => (
  <Trans i18nKey={i18nKey} components={{ guide: <span /> }} />
);
