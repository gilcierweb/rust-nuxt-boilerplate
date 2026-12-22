# -- Development 
FROM node:22-alpine AS development

WORKDIR /app

# Same pnpm as CI (.github/workflows/ci.yml): corepack without a
# packageManager field in package.json would download an arbitrary version.
RUN npm install -g pnpm@12.11.2

# pnpm-workspace.yaml is not optional: it carries the overrides and
# allowBuilds settings pnpm applies on top of the lockfile.
COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile

COPY . .

EXPOSE 3000

CMD ["pnpm", "dev", "--host", "0.0.0.0"]

# -- Build 
FROM node:22-alpine AS builder

WORKDIR /app

RUN npm install -g pnpm@12.11.2

COPY package.json pnpm-lock.yaml pnpm-workspace.yaml ./
RUN pnpm install --frozen-lockfile

COPY . .

# nuxt.config.ts defaults Nitro to the cloudflare_module preset (Cloudflare
# deploys). A container runs the Node server, so force node-server exactly as
# playwright.config.ts does; the output is then `.output/server/index.mjs`
# started by `node`.
RUN NITRO_PRESET=node-server pnpm build

# -- Production 
FROM node:22-alpine AS production

RUN addgroup -S nuxt && adduser -S nuxt -G nuxt

WORKDIR /app

COPY --from=builder /app/.output ./.output

RUN chown -R nuxt:nuxt /app
USER nuxt

EXPOSE 3000

ENV NITRO_HOST=0.0.0.0
ENV NITRO_PORT=3000
ENV NODE_ENV=production

HEALTHCHECK --interval=30s --timeout=5s \
    CMD wget -qO- http://localhost:3000/ || exit 1

CMD ["node", ".output/server/index.mjs"]
