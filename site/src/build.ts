// Builds the static site in dist/www from content/*.md: one HTML page and one raw .md copy per
// page, plus llms.txt, llms-full.txt and the OpenAPI spec. Fails on broken internal links.
import { copyFileSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { Marked, type Tokens } from "marked";
import { checkLinks } from "./links.ts";
import { diagram, icons } from "./markup.ts";

const SITE_URL = "https://altinokdarici.github.io/sunshine-workspaces";
const REPO_URL = "https://github.com/altinokdarici/sunshine-workspaces";
const NAME = "Sunshine Workspaces";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const contentDir = join(root, "content");
const out = join(root, "dist", "www");

type Page = {
  slug: string;
  title: string;
  nav: string;
  description: string;
  body: string;
};

// Order is the sidebar, llms.txt and llms-full.txt order.
const order = [
  "index",
  "getting-started",
  "concepts",
  "configuration",
  "authentication",
  "api",
  "box-images",
  "deployment",
  "releases",
];

function load(slug: string): Page {
  const raw = readFileSync(join(contentDir, `${slug}.md`), "utf8");
  const match = /^---\n([\s\S]*?)\n---\n/.exec(raw);
  if (!match?.[1]) {
    throw new Error(`${slug}.md: missing front matter`);
  }
  const meta = Object.fromEntries(
    match[1].split("\n").map((line) => {
      const i = line.indexOf(":");
      return [
        line.slice(0, i).trim(),
        line.slice(i + 1).trim(),
      ];
    }),
  );
  const { title, description } = meta;
  if (!title || !description) {
    throw new Error(`${slug}.md: front matter needs title and description`);
  }
  return {
    slug,
    title,
    nav: meta.nav ?? title,
    description,
    body: raw.slice(match[0].length).trim(),
  };
}

const pages = order.map(load);

const escapeHtml = (s: string) =>
  s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");

const slugify = (s: string) =>
  s
    .toLowerCase()
    .replace(/<[^>]+>/g, "")
    .replace(/&[a-z]+;/g, "")
    .replace(/[^a-z0-9 _-]/g, "")
    .trim()
    .replace(/[ _]+/g, "-");

// Pages live at /<slug>/ (the landing page at /), so relative links need the depth.
const baseFor = (slug: string) => (slug === "index" ? "./" : "../");
const htmlPath = (slug: string) => (slug === "index" ? "" : `${slug}/`);

// Authored links point at sibling markdown files (`configuration.md#auth`), which is right for
// the raw .md copies. HTML pages rewrite them to the page directories.
function rewriteHref(href: string, base: string): string {
  const m = /^([a-z0-9-]+)\.md(#.*)?$/.exec(href);
  if (!m?.[1]) {
    return href;
  }
  return `${base}${htmlPath(m[1])}${m[2] ?? ""}`;
}

type Heading = {
  depth: number;
  text: string;
  id: string;
};

function render(page: Page): {
  html: string;
  headings: Heading[];
} {
  const base = baseFor(page.slug);
  const headings: Heading[] = [];
  const marked = new Marked({
    gfm: true,
    walkTokens(token) {
      if (token.type === "link") {
        token.href = rewriteHref(token.href, base);
      }
    },
    renderer: {
      heading({ tokens, depth }: Tokens.Heading) {
        const html = this.parser.parseInline(tokens);
        const id = slugify(html);
        headings.push({
          depth,
          text: html.replace(/<[^>]+>/g, ""),
          id,
        });
        return `<h${depth} id="${id}"><a class="anchor" href="#${id}" aria-hidden="true" tabindex="-1">#</a>${html}</h${depth}>\n`;
      },
      code({ text, lang }: Tokens.Code) {
        const label = lang ? `<span class="code-lang">${escapeHtml(lang)}</span>` : "";
        const cls = lang ? ` class="language-${escapeHtml(lang)}"` : "";
        return `<div class="code">${label}<pre><code${cls}>${escapeHtml(text)}</code></pre></div>\n`;
      },
      table(token: Tokens.Table) {
        const head = token.header
          .map((c) => `<th>${this.parser.parseInline(c.tokens)}</th>`)
          .join("");
        const rows = token.rows
          .map(
            (r) =>
              `<tr>${r.map((c) => `<td>${this.parser.parseInline(c.tokens)}</td>`).join("")}</tr>`,
          )
          .join("\n");
        // Reference tables (name, default, description) render as a stacked list, which reads
        // better than three squeezed columns.
        const first = token.header[0]?.text;
        const ref =
          token.header.length === 3 &&
          (first === "Variable" || first === "Field") &&
          token.header[1]?.text === "Default";
        if (ref) {
          const items = token.rows
            .map((r) => {
              const [name, def, desc] = r.map((c) => this.parser.parseInline(c.tokens));
              return `<div class="ref-row"><dt>${name}</dt><dd class="ref-default"><span>Default</span> ${def}</dd><dd class="ref-desc">${desc}</dd></div>`;
            })
            .join("\n");
          return `<dl class="ref">${items}</dl>\n`;
        }
        return `<div class="table"><table><thead><tr>${head}</tr></thead><tbody>${rows}</tbody></table></div>\n`;
      },
    },
  });
  return {
    html: marked.parse(page.body, {
      async: false,
    }),
    headings,
  };
}

const css = readFileSync(join(root, "src", "style.css"), "utf8");
const js = readFileSync(join(root, "src", "copy.js"), "utf8");

function sidebar(current: string, base: string): string {
  const items = pages
    .filter((p) => p.slug !== "index")
    .map((p) => {
      const cur = p.slug === current ? ' aria-current="page"' : "";
      return `<li><a href="${base}${htmlPath(p.slug)}"${cur}>${escapeHtml(p.nav)}</a></li>`;
    })
    .join("");
  return `<nav class="sidebar" aria-label="Guide"><p class="sidebar-title">Guide</p><ul>${items}</ul></nav>`;
}

function toc(headings: Heading[]): string {
  const h2 = headings.filter((h) => h.depth === 2);
  if (h2.length < 3) {
    return "";
  }
  const items = h2.map((h) => `<li><a href="#${h.id}">${escapeHtml(h.text)}</a></li>`).join("");
  return `<nav class="toc" aria-label="On this page"><p class="sidebar-title">On this page</p><ul>${items}</ul></nav>`;
}

function layout(page: Page, main: string): string {
  const base = baseFor(page.slug);
  const isHome = page.slug === "index";
  const title = isHome ? `${NAME}: ${page.title}` : `${page.title} · ${NAME}`;
  const canonical = `${SITE_URL}/${htmlPath(page.slug)}`;
  const mdUrl = `${base}${page.slug}.md`;
  return `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${escapeHtml(title)}</title>
<meta name="description" content="${escapeHtml(page.description)}">
<link rel="canonical" href="${canonical}">
<link rel="alternate" type="text/markdown" href="${mdUrl}" title="Markdown">
<link rel="help" type="text/plain" href="${base}llms.txt" title="llms.txt">
<meta property="og:title" content="${escapeHtml(title)}">
<meta property="og:description" content="${escapeHtml(page.description)}">
<meta property="og:url" content="${canonical}">
<meta property="og:type" content="website">
<meta name="color-scheme" content="light dark">
<link rel="icon" href="${base}favicon.svg" type="image/svg+xml">
<style>${css}</style>
</head>
<body class="${isHome ? "home" : "doc"}">
<a class="skip" href="#main">Skip to content</a>
<header class="site-header">
  <div class="wrap header-inner">
    <a class="brand" href="${base}">${icons.logo}<span>Workspaces</span></a>
    <nav class="top-nav" aria-label="Main">
      <a href="${base}getting-started/"${page.slug === "getting-started" ? ' aria-current="page"' : ""}>Docs</a>
      <a href="${base}api/"${page.slug === "api" ? ' aria-current="page"' : ""}>API</a>
      <a href="${base}llms.txt">llms.txt</a>
      <a class="gh" href="${REPO_URL}" aria-label="GitHub repository">${icons.github}<span>GitHub</span></a>
    </nav>
  </div>
</header>
${main}
<footer class="site-footer">
  <div class="wrap footer-inner">
    <p>${NAME} · <a href="${REPO_URL}">GitHub</a> · <a href="${REPO_URL}/releases">Releases</a></p>
    <p><a href="${mdUrl}">This page as Markdown</a> · <a href="${base}llms.txt">llms.txt</a> · <a href="${base}llms-full.txt">llms-full.txt</a></p>
  </div>
</footer>
<script>${js}</script>
</body>
</html>
`;
}

function docPage(page: Page): string {
  const { html, headings } = render(page);
  const base = baseFor(page.slug);
  const i = order.indexOf(page.slug);
  const prev = i > 1 ? pages[i - 1] : undefined;
  const next = pages[i + 1];
  const pager = [
    prev
      ? `<a class="prev" href="${base}${htmlPath(prev.slug)}"><span>Previous</span>${escapeHtml(prev.nav)}</a>`
      : "<span></span>",
    next
      ? `<a class="next" href="${base}${htmlPath(next.slug)}"><span>Next</span>${escapeHtml(next.nav)}</a>`
      : "<span></span>",
  ].join("");
  return layout(
    page,
    `<div class="wrap doc-grid">
${sidebar(page.slug, base)}
<main id="main" class="prose">
<header class="doc-header"><h1>${escapeHtml(page.title)}</h1><p class="lead">${escapeHtml(page.description)}</p></header>
${html}
<nav class="pager" aria-label="Pagination">${pager}</nav>
</main>
${toc(headings)}
</div>`,
  );
}

function homePage(page: Page): string {
  const { html } = render(page);
  return layout(
    page,
    `<main id="main">
<section class="hero">
  <div class="wrap hero-inner">
    <p class="eyebrow">Open source · self-hosted · 0.x</p>
    <h1>${escapeHtml(page.title)}</h1>
    <p class="lead">${escapeHtml(page.description)}</p>
    <p class="cta">
      <a class="button primary" href="getting-started/">Get started</a>
      <a class="button" href="${REPO_URL}">${icons.github}View on GitHub</a>
    </p>
  </div>
</section>
<section class="diagram-section" aria-labelledby="how-it-works">
  <div class="wrap">
    <h2 id="how-it-works" class="section-title">How it works</h2>
    <figure class="diagram">${diagram}<figcaption>Source systems call the public API. The service keeps each workspace's state and inbox and runs one box per workspace; the agent host inside pulls messages, runs the agent and posts results back.</figcaption></figure>
  </div>
</section>
<div class="wrap prose home-prose">
${html}
</div>
</main>`,
  );
}

// Raw markdown copy: title and summary first, so each file stands alone.
const markdown = (page: Page) => `# ${page.title}\n\n> ${page.description}\n\n${page.body}\n`;

// One heading level down, outside code fences, so pages nest under the llms-full.txt title.
function demote(md: string): string {
  let fenced = false;
  return md
    .split("\n")
    .map((line) => {
      if (line.startsWith("```")) {
        fenced = !fenced;
      }
      return !fenced && /^#{1,5} /.test(line) ? `#${line}` : line;
    })
    .join("\n");
}

rmSync(out, {
  recursive: true,
  force: true,
});
mkdirSync(out, {
  recursive: true,
});

for (const page of pages) {
  const dir = join(out, htmlPath(page.slug));
  mkdirSync(dir, {
    recursive: true,
  });
  writeFileSync(join(dir, "index.html"), page.slug === "index" ? homePage(page) : docPage(page));
  writeFileSync(join(out, `${page.slug}.md`), markdown(page));
}

const home = pages[0];
if (!home) {
  throw new Error("no pages");
}
const llms = `# ${NAME}

> ${home.description}

Workspaces is a self-hosted service (Rust, single static binary with an embedded web UI) plus a box image. Callers use a REST API under \`/api/v1\` (OpenAPI 3.1). Releases are 0.x: minor versions may break the API, config or store. Each link below is the Markdown source of a page on ${SITE_URL}/.

## Docs

${pages.map((p) => `- [${p.slug === "index" ? "Overview" : p.title}](${SITE_URL}/${p.slug}.md): ${p.description}`).join("\n")}

## Optional

- [OpenAPI spec](${SITE_URL}/openapi.json): the public API contract (also served by every server at \`/api/v1/openapi.json\`).
- [Full docs in one file](${SITE_URL}/llms-full.txt): every page above, concatenated.
- [Source on GitHub](${REPO_URL}): code, design docs (\`docs/design\`) and per-crate READMEs.
`;
writeFileSync(join(out, "llms.txt"), llms);
writeFileSync(
  join(out, "llms-full.txt"),
  `# ${NAME} documentation\n\n> ${home.description}\n\nSource: ${SITE_URL}/\n\n${pages
    .map((p) => demote(markdown(p)))
    .join("\n---\n\n")}`,
);

copyFileSync(join(root, "..", "packages", "contract", "openapi.json"), join(out, "openapi.json"));
writeFileSync(join(out, "favicon.svg"), icons.favicon);
writeFileSync(join(out, ".nojekyll"), "");
writeFileSync(
  join(out, "404.html"),
  layout(
    {
      slug: "404",
      title: "Not found",
      nav: "",
      description: "This page doesn't exist.",
      body: "",
    },
    `<main id="main" class="wrap prose notfound"><h1>Not found</h1><p>That page doesn't exist. Try the <a href="${SITE_URL}/">home page</a> or the <a href="${SITE_URL}/getting-started/">guide</a>.</p></main>`,
  ).replace(/href="\.\.\/(?!\/)/g, `href="${SITE_URL}/`),
);

const problems = checkLinks(out);
if (problems.length > 0) {
  console.error(problems.join("\n"));
  process.exit(1);
}
console.log(`built ${pages.length} pages into ${out}`);
