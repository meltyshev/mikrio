import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

export default defineConfig({
  site: "https://meltyshev.github.io",
  base: "/mikrio",
  publicDir: "../../.cache/docs-input/public",
  outDir: "../../.cache/docs-site",
  devToolbar: { enabled: false },
  integrations: [
    starlight({
      title: "mikrio",
      // docs/404.md supplies the error page for GitHub Pages.
      disable404Route: true,
      description:
        "Embedded object storage with an optional local S3 endpoint.",
      favicon: "/mark.svg",
      head: [
        {
          tag: "script",
          attrs: {
            type: "module",
            src: "https://static.cloudflareinsights.com/beacon.min.js",
            "data-cf-beacon": JSON.stringify({
              token: "5892f5e9c6a740c79613a11c10b1af11",
            }),
          },
        },
      ],
      customCss: ["./src/docs.css"],
      components: {
        SiteTitle: "./src/components/SiteTitle.astro",
        Hero: "./src/components/Hero.astro",
      },
      social: [
        {
          icon: "github",
          label: "GitHub",
          href: "https://github.com/meltyshev/mikrio",
        },
      ],
      credits: false,
      sidebar: [
        { slug: "", label: "Overview" },
        {
          label: "Quickstarts",
          items: [
            { slug: "guides/python", label: "Python" },
            { slug: "guides/node", label: "Node.js" },
            { slug: "guides/rust", label: "Rust" },
            { slug: "guides/c", label: "C" },
          ],
        },
        {
          label: "S3 clients",
          items: [
            { slug: "guides/boto3", label: "Test uploads with boto3" },
            {
              slug: "guides/javascript-s3",
              label: "Connect the JavaScript SDK",
            },
          ],
        },
        {
          label: "Existing S3 buckets",
          items: [
            { slug: "guides/s3-cache", label: "Cache an object with boto3" },
            {
              slug: "guides/offline-upload",
              label: "Queue an upload offline in Node.js",
            },
          ],
        },
        {
          label: "S3 testing",
          items: [
            { slug: "guides/testing", label: "Test S3 failures" },
            { slug: "guides/testing-python", label: "Python" },
            { slug: "guides/testing-node", label: "Node.js" },
            { slug: "guides/testing-rust", label: "Rust" },
            { slug: "guides/testing-cli", label: "CLI" },
          ],
        },
        {
          label: "File recipes",
          items: [
            { slug: "guides/browser-upload", label: "Upload from the browser" },
            { slug: "guides/stream-file", label: "Stream a file" },
            { slug: "guides/multipart", label: "Upload in parts" },
            { slug: "guides/conditional-write", label: "Prevent overwrites" },
          ],
        },
        {
          label: "Reference",
          items: ["api", "compatibility", "operations", "support"],
        },
        {
          label: "Development",
          items: ["contributing", "building", "storage"],
        },
      ],
    }),
  ],
});
