import { TerminalSquare } from "lucide-react";

const logoModules = import.meta.glob<string>(
  [
    "../assets/provider-logos/*.svg",
    "!../assets/provider-logos/google.svg",
    "!../assets/provider-logos/openai-compatible.svg",
    "!../assets/provider-logos/lmstudio.svg",
    "!../assets/provider-logos/synthetic.svg",
  ],
  {
    eager: true,
    import: "default",
    query: "?url",
  },
);

const logoAssets = Object.freeze(
  Object.fromEntries(
    Object.entries(logoModules).map(([path, url]) => [
      path.slice(path.lastIndexOf("/") + 1, -4),
      url,
    ]),
  ),
) as Readonly<Record<string, string>>;

const logo = (asset: string): string => {
  const assetUrl = logoAssets[asset] ?? logoAssets.generic;
  if (!assetUrl) throw new Error(`Missing bundled provider logo: ${asset}`);
  return assetUrl;
};

export const providerLabel = (value: string): string =>
  value
    .split(/[-_]/)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join(" ");

const providerLogoAsset: Readonly<Record<string, string>> = {
  generic: "generic",
  openai: "openai",
  codex: "codex",
  cursor: "cursor",
  xai: "xai",
  "command-code": "command-code",
  commandcode: "command-code",
  anthropic: "claude",
  "anthropic-apikey": "claude",
  claude: "claude",
  kimi: "kimi",
  "kimi-code": "kimi",
  moonshot: "kimi",
  kiro: "kiro",
  nous: "nous",
  "openai-apikey": "openai",
  umans: "umans",
  "opencode-go": "opencode-go",
  neuralwatt: "neuralwatt",
  openrouter: "openrouter",
  "cline-pass": "cline",
  cline: "cline",
  orcarouter: "orcarouter",
  bizrouter: "bizrouter",
  groq: "groq",
  google: "gemini",
  "ai-studio": "gemini",
  "google-vertex": "vertex",
  vertex: "vertex",
  "google-antigravity": "antigravity",
  antigravity: "antigravity",
  "azure-openai": "azure",
  ollama: "ollama",
  "ollama-cloud": "ollama",
  vllm: "vllm",
  "lm-studio": "chutes",
  deepseek: "deepseek",
  devin: "devin",
  cerebras: "cerebras",
  chutes: "chutes",
  deepinfra: "deepinfra",
  hyperbolic: "hyperbolic",
  nscale: "nscale",
  vultr: "vultr",
  baseten: "baseten",
  sambanova: "sambanova",
  nebius: "nebius",
  digitalocean: "digitalocean",
  scaleway: "scaleway",
  featherless: "featherless",
  novita: "novita",
  together: "together",
  fireworks: "fireworks",
  firepass: "fireworks",
  huggingface: "huggingface",
  nvidia: "nvidia",
  venice: "venice",
  zai: "zai",
  "zhipu-bigmodel": "zai",
  "zhipu-bigmodel-coding": "zai",
  nanogpt: "nanogpt",
  synthetic: "chutes",
  siliconflow: "siliconflow",
  "qwen-cloud": "qwen",
  qwen: "qwen",
  "tencent-coding-plan": "tencent",
  volcengine: "volcengine",
  "volcengine-coding-plan": "volcengine",
  "volcengine-agent-plan": "volcengine",
  qianfan: "baidu",
  alibaba: "alibaba",
  "alibaba-token-plan": "alibaba",
  "alibaba-token-plan-intl": "alibaba",
  parallel: "parallel",
  zenmux: "zenmux",
  litellm: "litellm",
  mistral: "mistral",
  minimax: "minimax",
  "minimax-cn": "minimax",
  "opencode-zen": "opencode",
  "opencode-free": "opencode",
  "vercel-ai-gateway": "vercel",
  xiaomi: "xiaomi",
  "xiaomi-mimo": "xiaomi",
  "mimo-free": "xiaomi",
  mimo: "xiaomi",
  kilo: "kilo",
  "cloudflare-ai-gateway": "cloudflare",
  "cloudflare-workers-ai": "cloudflare",
  "github-copilot": "github-copilot",
  "gitlab-duo": "gitlab",
  iflow: "iflow",
  trae: "trae",
};

export const providerLogos: Readonly<Record<string, string>> = Object.fromEntries(
  Object.entries(providerLogoAsset).map(([provider, asset]) => [provider, logo(asset)]),
);

const COLOR_LOGOS: ReadonlySet<string> = new Set([
  "antigravity",
  "claude",
  "codex",
  "kiro",
  "qwen",
  "trae",
  "vertex",
  "umans",
  "orcarouter",
  "bizrouter",
  "nscale",
  "litellm",
]);

export const MONOCHROME_LOGOS: ReadonlySet<string> = new Set(
  Object.entries(providerLogoAsset)
    .filter(([, asset]) => !COLOR_LOGOS.has(asset))
    .map(([provider]) => provider),
);

export const ProviderGlyph = ({ provider }: { readonly provider: string }) => {
  const normalized = provider.trim().toLowerCase();
  const asset = providerLogoAsset[normalized] ?? "generic";
  const providerLogo = providerLogos[normalized] ?? providerLogos.generic;
  if (asset === "kimi") {
    return (
      <span
        className="provider-logo provider-logo-themed"
        data-testid={`provider-logo-${normalized}`}
      >
        <img src={providerLogos.kimi} alt="" aria-hidden="true" className="provider-logo-light" />
        <img src={logo("kimi-dark")} alt="" aria-hidden="true" className="provider-logo-dark" />
      </span>
    );
  }
  if (!providerLogo) return <TerminalSquare size={15} />;
  return (
    <img
      src={providerLogo}
      alt=""
      aria-hidden="true"
      data-testid={`provider-logo-${normalized}`}
      className={
        MONOCHROME_LOGOS.has(normalized)
          ? "provider-logo provider-logo-monochrome"
          : "provider-logo"
      }
    />
  );
};
