# OpenAI-compatible proxy for Cursor dashboard keys (crsr_…).
# Upstream: https://github.com/Randomblock1/cursor-openai-api
FROM oven/bun:1 AS builder

RUN apt-get update \
    && apt-get install -y --no-install-recommends git ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
RUN git clone --depth 1 https://github.com/Randomblock1/cursor-openai-api.git . \
    && bun install

FROM oven/bun:1

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY --from=builder /app /app

ENV PORT=8080 \
    HOST=0.0.0.0 \
    DEFAULT_MODEL=composer-2.5

EXPOSE 8080

HEALTHCHECK --interval=5s --timeout=3s --start-period=20s --retries=12 \
    CMD curl -sf http://127.0.0.1:8080/health || exit 1

CMD ["bun", "run", "start"]
