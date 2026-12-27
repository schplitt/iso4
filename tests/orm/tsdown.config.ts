import { defineConfig } from 'tsdown'

// One build each, so that they share no file: the sandbox finds no other one.
export default defineConfig([['drizzle', 'drizzle-orm'], ['kysely', 'kysely']].map(([name, library]) => ({
  entry: [`./src/${name}.ts`],
  outDir: `./dist/${name}`,
  format: 'esm',
  platform: 'neutral',
  target: ['es2024'],
  dts: false,
  deps: { onlyBundle: [library!] },
})))
