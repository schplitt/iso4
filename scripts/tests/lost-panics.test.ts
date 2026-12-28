import { execFileSync } from 'node:child_process'
import { cpSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, relative, resolve } from 'node:path'
import { expect, onTestFinished, test } from 'vitest'

const CRATES = resolve(import.meta.dirname, '../../crates')

// Strings are closed inside the attribute; raw ones, character literals, comments and inner brackets are not allowed.
const ATTRIBUTE = /\[(?:[^"'#/[\]]|(?<!\w)"(?:[^"\\]|\\[\s\S])*")*\]/.source
// All that may stand above the include: blank lines, `//` comments, `#![...]`, and `mod x;` with its attributes.
const ABOVE = new RegExp(`^(?:\\s*(?://[^\\n]*\\n|#!${ATTRIBUTE}|(?:#${ATTRIBUTE}\\s*)*(?:pub )?mod \\w+;))*\\s*$`)

interface Target { kind: string[], src_path: string, test: boolean }

// The files of the programs `cargo test` runs that do not include `crates/lost_panics.rs`.
function without(crates: string): string[] {
  // Started in `crates`, so that rustup finds the toolchain file. `--no-deps` needs neither the unpacked v8 nor the network.
  const metadata = execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], { cwd: crates, encoding: 'utf8' })
  const { packages, workspace_root: root } = JSON.parse(metadata) as { packages: { targets: Target[] }[], workspace_root: string }
  const targets = packages.flatMap((p) => p.targets).filter((t) => t.test)
  expect(targets).not.toEqual([])
  return targets.filter(({ kind, src_path: path }) => {
    const include = `${kind.includes('test') ? '' : '#[cfg(test)]\n'}#[path = "${relative(dirname(path), join(root, 'lost_panics.rs'))}"]\nmod lost_panics;\n`
    const [before, after] = readFileSync(path, 'utf8').split(include)
    return after === undefined || !ABOVE.test(before!)
  }).map((t) => relative(root, t.src_path))
}

test('every Rust test program includes crates/lost_panics.rs', () => {
  expect(without(CRATES), 'add the include above all other code (only comments, `#![...]` and `mod x;` may come before it), as in crates/pool/src/lib.rs or crates/pool/tests/lost_panics.rs').toEqual([])
})

// What `without` finds in a copy in which `instead` replaced the include of these files.
function withoutAfter(files: string[], instead: (include: string) => string): string[] {
  const copy = mkdtempSync(join(tmpdir(), 'iso4-lost-panics-'))
  onTestFinished(() => rmSync(copy, { recursive: true }))
  cpSync(CRATES, copy, { recursive: true, filter: (path) => !/\/(?:target|vendor|testdata|wpt)$/.test(path) })
  for (const file of files) {
    const path = join(copy, file)
    const text = readFileSync(path, 'utf8')
    const changed = text.replace(/(?:#\[cfg\(test\)\]\n)?#\[path = "\.\.\/\.\.\/lost_panics\.rs"\]\nmod lost_panics;\n/, instead)
    expect(changed).not.toBe(text)
    writeFileSync(path, changed)
  }
  return without(copy).sort()
}

test.each<[string, (include: string) => string]>([
  ['taken out', () => ''],
  ['in a comment', (include) => include.replace(/^(?=.)/gm, '// ')],
  ['in a block comment', (include) => `/*\n${include}*/\n`],
  ['in a block comment with text', (include) => `/*\ntext\n${include}*/\n`],
  ['in a block comment after a URL', (include) => `const URL: &str = "https://example.org"; /*\n${include}*/\n`],
  ['in a raw string', (include) => `const TEXT: &str = r#"\n${include}"#;\n`],
  ['in a module that is turned off', (include) => `#[cfg(any())]\nmod off {\n${include}}\n`],
  ['in such a module after a raw string', (include) => `#[doc = r"\\"]\nmod a;\n#[cfg(any())]\nmod off {\n#![doc = "]\nmod b;\n// "]\n${include}}\n`],
  ['turned off', (include) => `#[cfg(any())]\n${include}`],
  ['turned off above a blank line', (include) => `#[cfg(any())]\n\n${include}`],
  ['turned off above a comment', (include) => `#[cfg(any())]\n// text\n${include}`],
  ['turned off above a URL', (include) => `#[cfg(any())]\n#[doc = "https://example.org"]\n${include}`],
])('an include that is %s is found', (_, instead) => {
  const files = ['pool/src/lib.rs', 'server/tests/process.rs']
  expect(withoutAfter(files, instead)).toEqual(files)
})

test('an include below an attribute over several lines is accepted', () => {
  const attribute = '#![expect(\n    dead_code,\n    reason = "a \\"long\\" text, see https://example.org/[a]"\n)]\n'
  expect(withoutAfter(['types/src/lib.rs'], (include) => `${attribute}\n${include}`)).toEqual([])
  expect(withoutAfter(['types/src/lib.rs'], (include) => `${attribute}${include}`)).toEqual([])
})
