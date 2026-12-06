const ENDPOINT_SUFFIXES = [
  "/chat/completions",
  "/completions",
  "/responses",
  "/embeddings",
  "/messages",
  "/models",
];

function ipv4Octets(hostname: string): number[] | null {
  const match = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(hostname);
  if (!match) return null;
  const octets = match.slice(1).map(Number);
  return octets.every((octet) => octet <= 255) ? octets : null;
}

export function isLocalHost(hostname: string): boolean {
  const lower = hostname.toLowerCase().replace(/\.$/, "");
  if (!lower) return false;
  if (lower.startsWith("[")) {
    const v6 = lower.slice(1, -1);
    return (
      v6 === "::1" ||
      v6 === "::" ||
      /^f[cd][0-9a-f]{2}:/.test(v6) ||
      /^fe[89ab][0-9a-f]:/.test(v6) ||
      v6.startsWith("::ffff:127.")
    );
  }
  const octets = ipv4Octets(lower);
  if (octets) {
    const [a, b] = octets;
    return (
      a === 127 ||
      a === 10 ||
      a === 0 ||
      (a === 192 && b === 168) ||
      (a === 172 && b !== undefined && b >= 16 && b <= 31) ||
      (a === 169 && b === 254) ||
      (a === 100 && b !== undefined && b >= 64 && b <= 127)
    );
  }
  if (lower === "localhost" || lower.endsWith(".localhost") || !lower.includes(".")) return true;
  return /\.(local|lan|internal|intranet|home|home\.arpa|corp|test)$/.test(lower);
}

export function hasExplicitScheme(input: string): boolean {
  return /^[a-z][a-z0-9+.-]*:\/\//i.test(input);
}

export function normalizeBaseUrl(input: string): string {
  const trimmed = input.trim();
  if (!trimmed) throw new Error("Base URL is empty");
  let candidate = trimmed;
  if (!hasExplicitScheme(candidate)) {
    const host = candidate.replace(/^\/+/, "").split(/[/?#]/)[0] ?? "";
    const hostname = host.replace(/^.*@/, "").replace(/:\d+$/, "");
    candidate = `${isLocalHost(hostname) ? "http" : "https"}://${candidate.replace(/^\/+/, "")}`;
  }
  let url: URL;
  try {
    url = new URL(candidate);
  } catch {
    throw new Error(`Not a valid base URL: ${trimmed}`);
  }
  if (url.protocol !== "http:" && url.protocol !== "https:") {
    throw new Error(`Unsupported URL scheme "${url.protocol}//" — expected http:// or https://: ${trimmed}`);
  }
  let pathname = url.pathname.replace(/\/+$/, "");
  for (const suffix of ENDPOINT_SUFFIXES) {
    if (pathname.toLowerCase().endsWith(suffix)) {
      pathname = pathname.slice(0, -suffix.length);
      break;
    }
  }
  return `${url.origin}${pathname}`;
}

export function buildModelsUrl(baseUrl: string): string {
  const withSlash = baseUrl.endsWith("/") ? baseUrl : `${baseUrl}/`;
  return new URL("models", withSlash).toString();
}

export function slugify(value: string): string {
  return value
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .replace(/--+/g, "-");
}

export function suggestProviderId(endpoint: string): string {
  const url = new URL(normalizeBaseUrl(endpoint));
  const host = url.hostname.replace(/^www\./, "").replace(/^api\./, "");
  return slugify(`${host}${url.port ? `-${url.port}` : ""}`) || "provider";
}

export function dedupe(values: readonly string[]): string[] {
  return Array.from(new Set(values));
}
