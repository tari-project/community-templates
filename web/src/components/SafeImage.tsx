import { useState } from "react";

const ALLOWED_EXTENSIONS = [".png", ".jpg", ".jpeg", ".svg", ".webp", ".gif"];

function isDisallowedHost(hostname: string): boolean {
  const host = hostname.toLowerCase().replace(/\.$/, "");
  if (
    !host ||
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "0.0.0.0" ||
    host === "[::1]" ||
    host === "[::]" ||
    host.startsWith("[fe80:") ||
    host.startsWith("[fc") ||
    host.startsWith("[fd")
  ) {
    return true;
  }

  const ipv4 = host.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (ipv4) {
    const [a, b] = [Number(ipv4[1]), Number(ipv4[2])];
    if (
      a === 0 ||
      a === 10 ||
      a === 127 ||
      (a === 169 && b === 254) ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168)
    ) {
      return true;
    }
  }
  return false;
}

export function isValidLogoUrl(url: string): boolean {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "https:") return false;
    if (parsed.username || parsed.password || parsed.port) return false;
    if (isDisallowedHost(parsed.hostname)) return false;
    const path = parsed.pathname.toLowerCase();
    return ALLOWED_EXTENSIONS.some((ext) => path.endsWith(ext));
  } catch {
    return false;
  }
}

export default function SafeImage({
  url,
  alt,
  size,
  trusted = false,
}: {
  url: string | null;
  alt: string;
  size: number;
  /** Only render external images when trusted (e.g. admin-featured templates). */
  trusted?: boolean;
}) {
  const [erroredUrl, setErroredUrl] = useState<string | null>(null);
  const errored = url !== null && erroredUrl === url;

  if (!trusted || !url || !isValidLogoUrl(url) || errored) {
    return (
      <div
        style={{
          width: size,
          height: size,
          borderRadius: "var(--radius)",
          background: "var(--color-purple-dim)",
          display: "flex",
          alignItems: "center",
          justifyContent: "center",
          fontSize: size * 0.4,
          color: "var(--color-purple)",
          fontFamily: "var(--font-heading)",
          flexShrink: 0,
        }}
      >
        {(alt.trim().charAt(0) || "?").toUpperCase()}
      </div>
    );
  }

  return (
    <img
      src={url}
      alt={alt}
      referrerPolicy="no-referrer"
      crossOrigin="anonymous"
      onError={() => setErroredUrl(url)}
      style={{
        width: size,
        height: size,
        borderRadius: "var(--radius)",
        objectFit: "cover",
        flexShrink: 0,
      }}
    />
  );
}
