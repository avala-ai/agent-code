import { defineConfig } from '@playwright/test';

const localUrl = 'http://127.0.0.1:9090';
const baseURL = process.env.WASM_SERVER_URL || localUrl;

export default defineConfig({
  testDir: '.',
  testMatch: '*.spec.ts',
  timeout: 30_000,
  retries: 1,
  use: {
    // The Flutter WASM build is served by a local HTTP server.
    // Override with WASM_SERVER_URL env var if needed.
    baseURL,
    screenshot: 'only-on-failure',
    trace: 'on-first-retry',
  },
  // External servers are started by the caller. CI and local runs share
  // one isolated server for the same offline Flutter build.
  webServer: [localUrl, 'http://localhost:9090'].includes(baseURL) ? {
    command: process.env.SKIP_BUILD
      ? 'python3 serve_web.py'
      : 'cd .. && flutter build web --wasm --no-web-resources-cdn && python3 e2e/serve_web.py',
    url: localUrl,
    reuseExistingServer: !process.env.CI,
    timeout: 180_000,
  } : undefined,
  projects: [
    {
      name: 'chromium',
      use: { browserName: 'chromium' },
    },
  ],
});
