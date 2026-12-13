import {
  cpSync,
  existsSync,
  mkdirSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { basename, dirname, extname, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { parse, stringify } from "yaml";

const root = fileURLToPath(new URL("../../", import.meta.url));
const docs = resolve(root, "docs");
const input = resolve(root, ".cache/docs-input");
const examples = resolve(root, "examples");
const downloads = new Map();
const sourceUrl = "https://github.com/meltyshev/mikrio/blob/main/";

const repositoryPages = new Map([
  [resolve(root, "CONTRIBUTING.md"), "contributing.md"],
  [resolve(root, "SUPPORT.md"), "support.md"],
]);

rmSync(input, { recursive: true, force: true });
cpSync(new URL("./public/", import.meta.url), resolve(input, "public"), {
  recursive: true,
});

function siteLink(source, href) {
  if (/^(?:[a-z]+:|\/|#)/i.test(href)) {
    return href;
  }

  const [path, hash] = href.split("#");
  const target = resolve(dirname(source), path);

  if (!existsSync(target)) {
    throw new Error("Missing link " + href + " in " + source);
  }

  const anchor = hash ? "#" + hash : "";

  const page = target.startsWith(docs + sep)
    ? relative(docs, target)
    : repositoryPages.get(target);

  if (page && extname(page) === ".md") {
    const slug = page.split(sep).join("/").replace(/\.md$/, "");
    return "/mikrio/" + (slug === "index" ? "" : slug + "/") + anchor;
  }

  if (target.startsWith(examples + sep) && extname(target) !== ".md") {
    // Keep download URLs independent of the examples' layout in the checkout.
    const filename = basename(target);

    if (downloads.has(filename) && downloads.get(filename) !== target) {
      throw new Error("Conflicting example download: " + filename);
    }

    downloads.set(filename, target);
    return "/mikrio/examples/" + filename + anchor;
  }

  return sourceUrl + relative(root, target).split(sep).join("/") + anchor;
}

const pages = new Map(repositoryPages);

for (const name of readdirSync(docs, { recursive: true })) {
  if (name.endsWith(".md")) {
    pages.set(resolve(docs, name), name);
  }
}

for (const [source, name] of pages) {
  let markdown = readFileSync(source, "utf8");
  const frontmatter = markdown.match(/^---\n([\s\S]*?)\n---\n+/);
  const data = frontmatter ? parse(frontmatter[1]) : {};

  if (frontmatter) {
    markdown = markdown.slice(frontmatter[0].length);
  }

  const heading = markdown.match(/^# (.+)\n+/);

  if (!heading) {
    throw new Error("Missing page heading in " + name);
  }

  data.title = heading[1];
  markdown = markdown.slice(heading[0].length);

  // Keep checkout links in Markdown and render the tested source inside code fences.
  markdown = markdown.replace(
    /^```[^\n]*\n[\s\S]*?^```|\]\(([^)\s]+)\)/gm,
    (match, href) => {
      if (href) {
        return "](" + siteLink(source, href) + ")";
      }

      return match.replace(/^--8<-- "([^"]+)"$/m, (_, path) =>
        readFileSync(resolve(root, path), "utf8").trimEnd(),
      );
    },
  );

  const output = resolve(input, "pages", name);
  mkdirSync(dirname(output), { recursive: true });
  writeFileSync(output, "---\n" + stringify(data) + "---\n\n" + markdown);
}

for (const [filename, source] of downloads) {
  cpSync(source, resolve(input, "public/examples", filename));
}

// Earlier guide links use these download names.
for (const [previous, current] of [
  ["object.mjs", "store-note.mjs"],
  ["multipart.py", "upload_multipart.py"],
]) {
  cpSync(downloads.get(current), resolve(input, "public/examples", previous));
}
