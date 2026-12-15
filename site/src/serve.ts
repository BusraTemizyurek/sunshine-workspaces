// Serves dist/www under /sunshine-workspaces/, like GitHub Pages, for local previews.
import { createReadStream, existsSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { dirname, extname, join, normalize } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..", "dist", "www");
const prefix = "/sunshine-workspaces";
const port = Number(process.env.PORT ?? 4321);
const types: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".md": "text/markdown; charset=utf-8",
  ".txt": "text/plain; charset=utf-8",
  ".json": "application/json",
  ".svg": "image/svg+xml",
};

createServer((req, res) => {
  const url = new URL(req.url ?? "/", "http://localhost");
  if (!url.pathname.startsWith(`${prefix}/`)) {
    res
      .writeHead(302, {
        location: `${prefix}/`,
      })
      .end();
    return;
  }
  let file = join(root, normalize(decodeURIComponent(url.pathname.slice(prefix.length))));
  if (existsSync(file) && statSync(file).isDirectory()) {
    if (!url.pathname.endsWith("/")) {
      res
        .writeHead(301, {
          location: `${url.pathname}/`,
        })
        .end();
      return;
    }
    file = join(file, "index.html");
  }
  if (!file.startsWith(root) || !existsSync(file)) {
    res.writeHead(404, {
      "content-type": types[".html"],
    });
    createReadStream(join(root, "404.html")).pipe(res);
    return;
  }
  res.writeHead(200, {
    "content-type": types[extname(file)] ?? "application/octet-stream",
  });
  createReadStream(file).pipe(res);
}).listen(port, "127.0.0.1", () => {
  console.log(`http://127.0.0.1:${port}${prefix}/`);
});
