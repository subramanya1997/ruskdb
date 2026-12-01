# RuskDB Console

The web console for a RuskDB node: indexes, documents, search and API keys.
Next.js (App Router) with shadcn/ui, exported as static files and served
under `/console`. It talks to the node's REST API from the browser.

## Develop

Start a node on port 9200, then:

```bash
npm install
```

```bash
npm run dev
```

Open http://localhost:3000/console/. API calls are proxied to the node; set
`RUSKDB_DEV_URL` to use a different address.

## Structure

| Path | Contents |
|---|---|
| `src/app` | Routes. Each page only composes feature components. |
| `src/features/<name>` | One folder per area (`indexes`, `search`, `documents`, `keys`, `overview`) with its components, hooks and helpers. |
| `src/lib/api` | Typed API client, one file per resource. The only code that calls `fetch`. |
| `src/lib/auth` | API key storage and the hook that reads it. |
| `src/components/layout` | App shell, navigation, sign-in, providers. |
| `src/components/shared` | Small building blocks used by several features. |
| `src/components/ui` | shadcn/ui components, generated. Add more with `npx shadcn add <name>`. |

A feature imports from `lib`, `components` and other features' public
components, never the reverse. Data fetching goes through TanStack Query
hooks in each feature's `hooks` folder, with cache keys in `lib/query-keys.ts`.

## Build

```bash
npm run build
```

writes the static site to `out/`. `npm run build:worker` also copies it to
`deploy/cloudflare/assets/console` for deployment.
