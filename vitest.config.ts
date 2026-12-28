import { defineConfig } from 'vitest/config'

export default defineConfig({ test: { globalSetup: ['./planted-setup.ts'] } })
