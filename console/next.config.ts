import type { NextConfig } from "next";

const isDev = process.env.NODE_ENV === "development";

/**
 * The console is a static single-page app: it is exported to plain files and
 * served next to the RuskDB API, under /console. In development the API calls
 * are proxied to a local node so the browser sees one origin.
 */
const nextConfig: NextConfig = {
  basePath: "/console",
  trailingSlash: true,
  ...(isDev
    ? {
        async rewrites() {
          const node = process.env.RUSKDB_DEV_URL ?? "http://127.0.0.1:9200";
          return [{ source: "/_node/:path*", destination: `${node}/:path*` }];
        },
      }
    : { output: "export" as const }),
  turbopack: {
    rules: {
      "*.css": { loaders: ["@tailwindcss/turbopack"], as: "*.css" },
    },
  },
};

export default nextConfig;
