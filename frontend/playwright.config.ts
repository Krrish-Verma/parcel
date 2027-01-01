import { defineConfig } from '@playwright/test'

const baseURL = process.env.PARCEL_TEST_URL || 'http://127.0.0.1:3137'
export default defineConfig({
  testDir: 'e2e',
  workers: 1,
  use: {
    baseURL,
    launchOptions: { executablePath: process.env.PARCEL_CHROMIUM },
  },
  webServer: process.env.PARCEL_TEST_URL ? undefined : {
    command: 'python3 ../scripts/browser-server.py',
    url: `${baseURL}/api/health`,
    timeout: 60_000,
  },
})
