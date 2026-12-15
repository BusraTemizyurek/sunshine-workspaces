import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";

const SITE_PREFIX = "https://altinokdarici.github.io/sunshine-workspaces/";

function files(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const p = join(dir, name);
    return statSync(p).isDirectory()
      ? files(p)
      : [
          p,
        ];
  });
}

// Every relative href/src in the HTML pages, and every site URL in llms.txt, must point at a
// built file, and a #fragment at an id in it. Returns one line per problem.
export function checkLinks(out: string): string[] {
  const problems: string[] = [];
  const ids = new Map<string, Set<string>>();
  const idsOf = (file: string) => {
    let set = ids.get(file);
    if (!set) {
      set = new Set(
        [
          ...readFileSync(file, "utf8").matchAll(/\sid="([^"]+)"/g),
        ].map((m) => m[1] ?? ""),
      );
      ids.set(file, set);
    }
    return set;
  };
  const check = (from: string, target: string, link: string) => {
    const [path = "", fragment] = target.split("#");
    let file = path === "" ? from : path;
    if (existsSync(file) && statSync(file).isDirectory()) {
      file = join(file, "index.html");
    }
    if (!existsSync(file)) {
      problems.push(`${relative(out, from)}: broken link ${link}`);
    } else if (fragment && file.endsWith(".html") && !idsOf(file).has(fragment)) {
      problems.push(`${relative(out, from)}: missing anchor ${link}`);
    }
  };

  for (const file of files(out)) {
    if (file.endsWith(".html") && !file.endsWith("404.html")) {
      const html = readFileSync(file, "utf8");
      for (const m of html.matchAll(/\s(?:href|src)="([^"]+)"/g)) {
        const link = m[1] ?? "";
        if (/^(https?:|mailto:)/.test(link)) {
          continue;
        }
        check(file, link.startsWith("#") ? link : resolve(dirname(file), link), link);
      }
    }
    if (file.endsWith("llms.txt") || file.endsWith(".md")) {
      const text = readFileSync(file, "utf8");
      for (const m of text.matchAll(/\]\(([^)\s]+)\)/g)) {
        const link = m[1] ?? "";
        if (link.startsWith(SITE_PREFIX)) {
          check(file, join(out, link.slice(SITE_PREFIX.length)), link);
        } else if (!/^(https?:|mailto:|#)/.test(link)) {
          check(file, resolve(dirname(file), link.split("#")[0] ?? ""), link);
        }
      }
    }
  }
  return problems;
}
