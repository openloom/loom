// @ts-check
import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

export default defineConfig({
  site: "https://loom-docs.localhost",
  integrations: [
    starlight({
      title: "Loom",
      description:
        "Give each worktree its own independent copy of large SDKs, fixtures, and archives without a daemon.",
      customCss: ["./src/styles/custom.css"],
      social: [
        {
          label: "GitHub",
          icon: "github",
          href: "https://github.com/openloom/loom",
        },
      ],
      sidebar: [
        {
          label: "Start Here",
          items: [
            { label: "Overview", link: "/" },
            { label: "First Five Minutes", link: "/getting-started/" },
            { label: "Loom as Infrastructure", link: "/guides/loom-as-infrastructure/" },
            { label: "When to Use Something Else", link: "/compare/" },
          ],
        },
        {
          label: "Guides",
          items: [
            {
              label: "Two Worktrees, One SDK",
              link: "/guides/two-worktrees-one-sdk/",
            },
            {
              label: "Where Did My Disk Space Go?",
              link: "/guides/where-did-my-disk-space-go/",
            },
            {
              label: "Should I Sync My Build Directory?",
              link: "/guides/sync-build-directory/",
            },
            {
              label: "Upgrades and Store Compatibility",
              link: "/guides/store-upgrades/",
            },
          ],
        },
        {
          label: "Reference",
          items: [{ label: "CLI Reference", link: "/reference/cli/" }],
        },
      ],
    }),
  ],
});
