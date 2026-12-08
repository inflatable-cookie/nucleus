import { build } from "esbuild";
import { mkdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));

export async function buildEngineBoard(out, source = root) {
  await mkdir(out, { recursive: true });
  const bundle = await build({
    absWorkingDir: source,
    entryPoints: ["client/web/engine-index.tsx"],
    outfile: "app.js",
    write: false,
    bundle: true,
    platform: "browser",
    format: "esm",
    alias: { "react-native": "react-native-web" },
    plugins: [
      {
        name: "web-shell",
        setup(api) {
          api.onResolve({ filter: /^\./ }, (args) => {
            const target = resolve(args.resolveDir, args.path);
            if (
              args.importer.startsWith(join(source, "client") + "/") &&
              (target === join(source, "client/shell") ||
                target === join(source, "client/shell/index"))
            ) {
              return { path: join(source, "client/web/shell.tsx") };
            }
            return null;
          });
        },
      },
    ],
    minify: true,
  });
  await writeFile(join(out, "app.js"), bundle.outputFiles[0].contents);
  await writeFile(
    join(out, "index.html"),
    '<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>Nucleus</title><style>html,body,#root{height:100%;margin:0}</style></head><body><div id="root"></div><script type="module" src="/app.js"></script></body></html>',
  );
}

if (process.argv[1] && resolve(process.argv[1]) === import.meta.filename) {
  if (!process.argv[2])
    throw Error("Usage: effigy engine:board-build -- /absolute/asset-directory");
  await buildEngineBoard(process.argv[2]);
}
