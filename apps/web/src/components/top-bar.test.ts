import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterAll, describe, expect, it, vi } from "vitest";
import { TopBar } from "./top-bar.js";

vi.hoisted(() => {
  vi.stubGlobal("addEventListener", vi.fn());
});

afterAll(() => vi.unstubAllGlobals());

describe("TopBar", () => {
  it.each([
    {
      ns: "default",
      section: "workspaces",
      destination: "/",
    },
    {
      ns: "team one",
      section: "namespaces",
      destination: "/?ns=team%20one",
    },
  ] as const)(
    "shows one Workspaces link in the $section section",
    ({ ns, section, destination }) => {
      const markup = renderToStaticMarkup(
        createElement(TopBar, {
          ns,
          section,
        }),
      );
      const links = markup.match(/<a\b[^>]*>[\s\S]*?<\/a>/g) ?? [];
      const workspaces = links.filter((link) => link.replace(/<[^>]*>/g, "") === "Workspaces");

      expect(workspaces).toHaveLength(1);
      expect(workspaces[0]).toContain(`href="${destination}"`);
      const active = links.filter((link) => link.includes('aria-current="page"'));
      expect(active).toHaveLength(1);
      expect(active[0]).toContain(section === "workspaces" ? ">Workspaces</a>" : ">Namespaces</a>");
      expect(links).toContain('<a href="/api/v1/docs" target="_blank" rel="noopener">API</a>');
    },
  );
});
