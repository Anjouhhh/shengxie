/**
 * Placeholder wordmark for 声写 (Shengxie) until the brand artwork from
 * docs/shengxie/icon.svg is finalised (plan T0b). Drawn as SVG text so it
 * scales with `width` like the upstream wordmark it replaces.
 */
/** The product name itself, not UI copy, so it is not translated. */
const WORDMARK = "声写";

const ShengxieTextLogo = ({
  width,
  height,
  className,
}: {
  width?: number;
  height?: number;
  className?: string;
}) => (
  <svg
    width={width}
    height={height}
    className={className}
    viewBox="0 0 240 96"
    role="img"
    aria-label="声写 Shengxie"
  >
    <text
      x="0"
      y="72"
      fontSize="80"
      fontWeight="700"
      fill="currentColor"
      fontFamily='"Microsoft YaHei UI", "Microsoft YaHei", "PingFang SC", "Noto Sans CJK SC", sans-serif'
    >
      {WORDMARK}
    </text>
  </svg>
);

export default ShengxieTextLogo;
