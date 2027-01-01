# Vendure server with this plugin installed from a local build. Context: plugins/vendure.
FROM node:26-bookworm-slim@sha256:91800df00693b328158b9ed5ed77eb28d63afdba500fed37789eed57dc17e214
WORKDIR /plugin
COPY package.json package-lock.json ./
RUN npm ci --no-audit --no-fund
COPY tsconfig.json tsconfig.build.json ./
COPY src ./src
RUN npm run build && npm pack --pack-destination /tmp && mv /tmp/nerdcash-vendure-payment-zcash-*.tgz /tmp/plugin.tgz

WORKDIR /app
COPY e2e/app/package.json e2e/app/package-lock.json ./
RUN npm ci --no-audit --no-fund && npm install --no-save --no-audit --no-fund /tmp/plugin.tgz
COPY e2e/app ./
RUN npm run build
EXPOSE 3000
COPY e2e/entrypoint.sh /entrypoint.sh
CMD ["/entrypoint.sh"]
