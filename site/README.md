# @workspaces/site

The project website, published to GitHub Pages at
<https://altinokdarici.github.io/sunshine-workspaces/> by `.github/workflows/pages.yml`.

`content/*.md` is the single source of truth. `pnpm --filter @workspaces/site build` renders
it with `marked` into `dist/www`: one HTML page per file, a raw `.md` copy of each page,
`llms.txt`, `llms-full.txt` and `openapi.json` (copied from `packages/contract`). The build
fails on broken internal links or anchors. `pnpm --filter @workspaces/site serve` previews it
at `http://127.0.0.1:4321/sunshine-workspaces/`.

## Boundaries

- Static output only: no client framework, no runtime JavaScript beyond copy buttons.
  Content must never be hidden behind JS.
- Document only what exists on `main`; mark anything else as planned.
- Not imported by any other package, and imports none.
