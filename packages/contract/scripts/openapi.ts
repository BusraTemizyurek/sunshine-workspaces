// Writes openapi.json from the built contract.
// `--check` instead fails if the file is stale or not a valid OpenAPI 3.1 document.
import { readFileSync, writeFileSync } from "node:fs";
import SwaggerParser from "@apidevtools/swagger-parser";
import { openApiDocument } from "../dist/openapi.js";

const out = new URL("../openapi.json", import.meta.url);
const doc = openApiDocument();
const text = `${JSON.stringify(doc, null, 2)}\n`;

if (process.argv.includes("--check")) {
  if (readFileSync(out, "utf8") !== text) {
    console.error(
      "openapi.json is stale; run `pnpm --filter @workspaces/contract build` and commit it.",
    );
    process.exit(1);
  }
  await SwaggerParser.validate(structuredClone(doc) as never);
  console.log("openapi.json is up to date and valid OpenAPI 3.1.");
} else {
  writeFileSync(out, text);
}
