# docs

This is the code for [Lewdware's website](https://lewdware.net), built using
Astro and Starlight and hosted on Cloudflare Pages. View it locally by running
`pnpm dev`. Use Node.js 22.23.4 or newer and pnpm.

## Lua Mode API

The mode API page is generated from `../shared/src/lua/api.lua` using
`src/lib/parse-luacats.ts` and `src/pages/reference/lua-api.astro`.

## Version manifests

This site hosts the generated version manifest (`src/data/latest.json`),
allowing programs (the config app and the pack editor, which ship in the same
installers) to query the latest version of Lewdware and get the correct
download link.
