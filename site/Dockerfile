FROM node:24-slim

WORKDIR /app

# Copy only production website files (zero npm install needed; pure Node 24 built-ins)
COPY package.json server.mjs ./
COPY lib ./lib
COPY public ./public

RUN mkdir -p /app/data && chown -R node:node /app

USER node

ENV NODE_ENV=production \
    HOST=0.0.0.0 \
    PORT=3195 \
    DATA_DIR=/app/data

EXPOSE 3195

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
  CMD node -e "fetch('http://127.0.0.1:3195/api/health').then(r => process.exit(r.ok ? 0 : 1)).catch(() => process.exit(1))"

CMD ["node", "server.mjs"]
