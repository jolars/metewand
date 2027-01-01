import { mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { createDocument } from "@mixmark-io/domino";
import TurndownService from "turndown";
import { tables } from "turndown-plugin-gfm";

const root = fileURLToPath(new URL("../.vitepress/dist/", import.meta.url));
const converter = new TurndownService({
  headingStyle: "atx",
  codeBlockStyle: "fenced",
});
converter.use(tables);

async function* pages(directory) {
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) yield* pages(path);
    else if (entry.name.endsWith(".html") && entry.name !== "404.html")
      yield path;
  }
}

const routes = {};
for await (const path of pages(root)) {
  const document = createDocument(await readFile(path, "utf8"));
  const content = document.getElementById("VPContent");
  if (!content) throw new Error(`Missing page content in ${path}`);
  for (const element of content.querySelectorAll(
    "script, style, nav, aside, footer, button, svg, .header-anchor, .VPDocFooter, .VPDocAside, .lang",
  )) {
    element.remove();
  }
  for (const name of content.querySelectorAll(".VPHero .name")) {
    name.appendChild(document.createTextNode(" "));
  }
  for (const group of content.querySelectorAll(".vp-code-group")) {
    const tabs = group.querySelector(".tabs");
    const labels = tabs.querySelectorAll("label");
    const blocks = group.querySelector(".blocks");
    // Inserting titles changes the live children collection.
    Array.from(blocks.children).forEach((block, index) => {
      const title = document.createElement("p");
      title.textContent = labels[index].textContent;
      blocks.insertBefore(title, block);
    });
    tabs.remove();
  }
  for (const code of content.querySelectorAll("pre code")) {
    const language = code.closest("pre").parentElement.className.match(
      /(?:^|\s)language-([\w-]+)/,
    )?.[1];
    if (language) code.className = `language-${language}`;
    // Strip syntax highlighting while preserving the code and whitespace.
    code.textContent = code.textContent;
  }
  const markdown = converter.turndown(content) + "\n";
  const name = relative(root, path).replace(/\.html$/, ".md");
  const target = join(root, "markdown", name);
  await mkdir(join(target, ".."), { recursive: true });
  await writeFile(target, markdown);
  const route = "/" + name.replace(/\.md$/, "").replace(/(^|\/)index$/, "$1");
  routes[route] = `/markdown/${name}`;
}
await writeFile(
  join(root, "markdown-routes.json"),
  JSON.stringify(routes, null, 2) + "\n",
);
console.log(`Generated Markdown for ${Object.keys(routes).length} pages.`);
