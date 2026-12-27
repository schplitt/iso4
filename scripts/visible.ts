#!/usr/bin/env node

// Lists what users of each package can notice besides its types: error codes,
// limits, option defaults, environment variables, the names a sandbox has and the
// supported systems. One file per package: `__snapshots__/visible.txt`.
//
// Names are read from the code. Values are read from the `visible-values.txt` next
// to the code, and tests there compare them with the code.
//
// node scripts/visible.ts          writes the lists
// node scripts/visible.ts check    fails if a list is not what the code says
// node scripts/visible.ts remark <base commit>    names the lists that changed since then without a changeset

import { execFileSync } from 'node:child_process'
import { appendFileSync, existsSync, globSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { dirname, join, resolve } from 'node:path'
import process from 'node:process'
import ts from 'typescript'

const ROOT = resolve(import.meta.dirname, '..')
const UNKNOWN = '?'
export const INTERNAL = '# Switches between our own programs. No promise to users.'

interface Manifest {
  name: string
  private?: boolean
  exports?: Record<string, unknown>
  bin?: Record<string, string>
  engines?: Record<string, string>
  os?: string[]
  cpu?: string[]
  optionalDependencies?: Record<string, string>
}

const read = (path: string): string => readFileSync(path, 'utf8')
const files = (root: string, pattern: string): string[] => globSync(pattern, { cwd: root }).sort().map((path) => join(root, path))

function rows(path: string): string[] {
  return existsSync(path) ? read(path).split('\n').filter((line) => line && !line.startsWith('#')) : []
}

// The TypeScript code of one package.
class Code {
  private readonly sources: ts.SourceFile[]
  private readonly nodes: ts.Node[] = []

  constructor(paths: string[]) {
    this.sources = paths.map((path) => ts.createSourceFile(path, read(path), ts.ScriptTarget.Latest, true))
    const visit = (node: ts.Node): void => {
      this.nodes.push(node)
      ts.forEachChild(node, visit)
    }
    this.sources.forEach(visit)
  }

  all<T extends ts.Node>(is: (node: ts.Node) => node is T): T[] {
    return this.nodes.filter(is)
  }

  // The names in `export { … } from` and `export type { … } from` of the entry `index.ts`.
  exported(): Set<string> {
    return new Set(this.all(ts.isExportSpecifier)
      .filter((node) => node.getSourceFile().fileName.endsWith('/index.ts'))
      .map((node) => node.name.text))
  }

  // The one value of a reference: the constant `NAME`, the default of `options.name`, or that of a parameter as `function(name)`.
  value(reference: string): string | number | boolean | undefined {
    const [, owner, parameter] = /^(\w+)\((\w+)\)$/.exec(reference) ?? []
    const places = reference.startsWith('options.')
      ? this.all(ts.isBinaryExpression)
          .filter(({ operatorToken, left }) => operatorToken.kind === ts.SyntaxKind.QuestionQuestionToken && left.getText().replace('?.', '.') === reference)
          .map(({ right }) => right)
      : owner
        ? this.all(ts.isFunctionDeclaration).filter(({ name }) => name?.text === owner).flatMap(({ parameters }) => parameters.filter(({ name }) => name.getText() === parameter).map(({ initializer }) => initializer))
        : this.all(ts.isVariableDeclaration).filter((node) => node.name.getText() === reference && ts.isSourceFile(node.parent.parent.parent)).map(({ initializer }) => initializer)
    const found = new Set(places.map((node) => node && this.evaluate(node)))
    return found.size === 1 ? [...found][0] : undefined
  }

  private evaluate(node: ts.Expression): string | number | boolean | undefined {
    if (ts.isNumericLiteral(node))
      return Number(node.text)
    if (ts.isStringLiteralLike(node))
      return node.text
    if (node.kind === ts.SyntaxKind.TrueKeyword || node.kind === ts.SyntaxKind.FalseKeyword)
      return node.kind === ts.SyntaxKind.TrueKeyword
    if (ts.isParenthesizedExpression(node))
      return this.evaluate(node.expression)
    if (ts.isIdentifier(node))
      return this.value(node.text)
    if (!ts.isBinaryExpression(node))
      return undefined
    const [left, right] = [this.evaluate(node.left), this.evaluate(node.right)]
    if (typeof left !== 'number' || typeof right !== 'number')
      return undefined
    switch (node.operatorToken.kind) {
      case ts.SyntaxKind.AsteriskToken: return left * right
      case ts.SyntaxKind.SlashToken: return left / right
      case ts.SyntaxKind.PlusToken: return left + right
      case ts.SyntaxKind.MinusToken: return left - right
      default: return undefined
    }
  }

  // The strings in the array or set `name`.
  strings(name: string): string[] {
    const list = this.all(ts.isVariableDeclaration).find((node) => node.name.getText() === name)?.initializer
    const array = list && ts.isNewExpression(list) ? list.arguments?.[0] : list
    return array && ts.isArrayLiteralExpression(array) ? array.elements.filter(ts.isStringLiteral).map((node) => node.text) : []
  }
}

// Error codes: those of the exported unions, and those the code gives to an error.
function errors(code: Code): string[] {
  const typed = new Map<string, string[]>()
  for (const union of code.all(ts.isTypeAliasDeclaration)) {
    if (!union.name.text.endsWith('ErrorCode') || !ts.isUnionTypeNode(union.type))
      continue
    for (const { literal } of union.type.types.filter(ts.isLiteralTypeNode)) {
      if (ts.isStringLiteral(literal))
        typed.set(literal.text, [...typed.get(literal.text) ?? [], union.name.text])
    }
  }
  const compared = [ts.SyntaxKind.EqualsEqualsEqualsToken, ts.SyntaxKind.ExclamationEqualsEqualsToken]
  const other = code.all(ts.isStringLiteral)
    .filter(({ text, parent }) => /^ERR_[A-Z0-9_]+$/.test(text) && !typed.has(text) && !(ts.isBinaryExpression(parent) && compared.includes(parent.operatorToken.kind)))
  return [...[...typed].map(([name, unions]) => `error | ${name} | ${unions.sort().join(', ')}`), ...other.map(({ text }) => `error | ${text} | not in the types`)]
}

function environment(code: Code): string[] {
  // `env` of `import { env } from 'node:process'`, by file, under the name it has there.
  const imported = new Set(code.all(ts.isImportSpecifier)
    .filter(({ name, propertyName, parent }) => (propertyName ?? name).text === 'env' && /^['"](?:node:)?process['"]$/.test(parent.parent.parent.moduleSpecifier.getText()))
    .map((node) => `${node.getSourceFile().fileName}:${node.name.text}`))
  const isEnvironment = (node: ts.Expression): boolean => /^(?:globalThis\.)?process\.env$/.test(node.getText()) || imported.has(`${node.getSourceFile().fileName}:${node.getText()}`)
  const names = [...code.all(ts.isPropertyAccessExpression), ...code.all(ts.isElementAccessExpression)]
    .filter((node) => isEnvironment(node.expression))
    .map((node) => ts.isPropertyAccessExpression(node) ? node.name.text : ts.isStringLiteral(node.argumentExpression) ? node.argumentExpression.text : UNKNOWN)
  const taken = code.all(ts.isVariableDeclaration)
    .flatMap(({ name, initializer }) => ts.isObjectBindingPattern(name) && initializer && isEnvironment(initializer) ? [...name.elements] : [])
    .map(({ name, propertyName, dotDotDotToken }) => dotDotDotToken ? UNKNOWN : (propertyName ?? name).getText().replace(/['"]/g, ''))
  return [...[...names, ...taken].map((name) => `env | ${name} | read by the package`), ...code.strings('CHILD_ENV').map((name) => `env | ${name} | passed on to the runtime`)]
}

// Fills in what the code says for each `=reference`, and adds the optional fields nobody listed.
function options(code: Code, listed: string[]): string[] {
  const lines = listed.map((row) => row.replace(/=([\w.()]+)/, (_, reference: string) => String(code.value(reference) ?? UNKNOWN)))
  const exported = code.exported()
  const fields = code.all(ts.isInterfaceDeclaration)
    .filter(({ name }) => exported.has(name.text) && /(?:Options|Limits?|Rule|Target)$/.test(name.text))
    .flatMap(({ name, members }) => members.filter(ts.isPropertySignature).map((member) => ({ name: `${name.text}.${member.name.getText()}`, optional: member.questionToken !== undefined })))
  const names = new Set(listed.map((row) => row.split(' | ')[1]))
  const missing = fields.filter(({ name, optional }) => optional && !names.has(name)).map(({ name }) => `option | ${name} | ${UNKNOWN}`)
  const gone = [...names].filter((name) => /^\w+\.\w+$/.test(name!) && !fields.some((field) => field.name === name))
  return [...lines, ...missing, ...gone.map((name) => `option | ${name} | ${UNKNOWN} not in the code any more`)]
}

// The runtime, which ships as the program of the platform packages.
function runtime(root: string, listed: string[]): { visible: string[], internal: string[] } {
  const visible: string[] = []
  const internal: string[] = []
  const sources = files(root, 'crates/*/src/**/*.rs').map((path) => ({ path, code: read(path).replace(/^\s*\/\/.*$/gm, '') }))
  const tests = sources.flatMap(({ path, code }) => [...code.matchAll(/#\[cfg\(test\)\]\n\s*(?:pub(?:\(\w+\))? )?mod (\w+);/g)].map(([, name]) => join(dirname(path), `${name}.rs`)))
  for (const { path, code } of sources.filter(({ path }) => !tests.includes(path))) {
    // Without the modules and functions only tests have.
    const text = code.replace(/^( *)#\[cfg\((?:test|all\(test\b.*\))\)\]\n(?:\1#\[.*\n)*\1\S.*\{\n[\s\S]*?^\1\}$/gm, '')
    for (const [, name] of text.matchAll(/"(ERR_[A-Z0-9_]+)"/g))
      visible.push(`error | ${name} | not in the types`)
    for (const [, name] of text.matchAll(/env!\(\s*"(ISO4_\w+)"/g))
      internal.push(`build | ${name}`)
    const names = [
      ...[...text.matchAll(/(?<!env!\(\s*)"(ISO4_[A-Z0-9_]+)"/g)].map(([, name]) => name!),
      ...[...text.matchAll(/\benv::var(?:_os)?\(\s*(?:"(\w+)"|(\w+))/g)].map(([, name, constant]) => name ?? new RegExp(`\\b${constant}: &str = "(\\w+)"`).exec(text)?.[1] ?? UNKNOWN),
    ]
    visible.push(...names.filter((name) => !/^ISO4_(?:TEST|BENCH)_/.test(name)).map((name) => `env | ${name} | read by the runtime`))
    for (const [, name] of text.matchAll(/_SPECIFIER: &str = "([^"]+)"/g)) {
      if (!listed.some((row) => row.startsWith(`module | ${name} | `)))
        visible.push(`module | ${name} | ${UNKNOWN}`)
    }
    if (path.endsWith('/main.rs')) {
      for (const [, name] of text.matchAll(/"(--[a-z-]+)"\s*(?:if\b|=>)/g))
        internal.push(`argument | ${path.split('/').at(-3)} | ${name}`)
    }
  }
  return { visible, internal }
}

function manifest(dir: string): string[] {
  const { exports = {}, bin = {}, engines = {}, os = [], cpu = [], optionalDependencies = {} } = JSON.parse(read(join(dir, 'package.json'))) as Manifest
  const platforms = Object.keys(optionalDependencies).map((name) => {
    const { os, cpu } = JSON.parse(read(join(dir, '..', name.replace('@iso4/', 'iso4-'), 'package.json'))) as Manifest
    return `system | ${os} ${cpu} | ${name}`
  })
  return [
    ...Object.keys(exports).map((name) => `entry | ${name}`),
    ...Object.keys(bin).map((name) => `program | ${name}`),
    ...Object.entries(engines).map(([name, range]) => `system | ${name} | ${range}`),
    ...os.flatMap((name) => cpu.map((arch) => `system | ${name} ${arch}`)),
    ...platforms,
  ]
}

const sorted = (lines: string[]): string[] => [...new Set(lines)].sort()

// The text of each list by its path from `root`.
export function visibleLists(root: string): Map<string, string> {
  const lists = new Map<string, string>()
  for (const path of files(root, 'packages/*/package.json')) {
    const dir = dirname(path)
    const { name, private: hidden } = JSON.parse(read(path)) as Manifest
    if (hidden)
      continue
    const isSandbox = name === '@iso4/sandbox'
    const code = new Code(files(root, join(dir.slice(root.length + 1), 'src/**/*.ts')))
    const listed = [
      ...rows(join(dir, 'src/visible-values.txt')),
      ...isSandbox ? files(root, 'crates/*/src/visible-values.txt').flatMap(rows) : [],
    ]
    const typed = errors(code)
    const program = isSandbox ? runtime(root, listed) : { visible: [], internal: [] }
    const reserved = code.strings('RUNTIME_OWNED_GLOBALS')
    const visible = [
      ...manifest(dir),
      ...typed,
      ...environment(code),
      ...options(code, listed),
      // A code the types have is listed with them.
      ...program.visible.filter((line) => !typed.some((other) => other.startsWith(line.replace(/[^|]+$/, '')))),
      ...code.strings('SANDBOX_GLOBALS').map((global) => `global | ${global}`),
      ...reserved.map((global) => `reserved global | ${global}`),
    ]
    const head = [`# What users of ${name} can notice, besides the types in tsnapi/.`, '# Made by `pnpm visible`. Do not edit.', '']
    const internal = program.internal.length > 0 ? ['', INTERNAL, '', ...sorted(program.internal)] : []
    lists.set(join(dir.slice(root.length + 1), '__snapshots__/visible.txt'), `${[...head, ...sorted(visible), ...internal].join('\n')}\n`)
  }
  return lists
}

// The lists on disk that belong to no public package.
const leftOver = (root: string, lists: Map<string, string>): string[] => globSync('packages/*/__snapshots__/visible.txt', { cwd: root }).filter((path) => !lists.has(path))

// Writes the lists. Returns what still needs a person, one message each.
export function write(root: string): string[] {
  const lists = visibleLists(root)
  leftOver(root, lists).forEach((path) => rmSync(join(root, path)))
  for (const [path, text] of lists) {
    mkdirSync(dirname(join(root, path)), { recursive: true })
    writeFileSync(join(root, path), text)
  }
  return problems(root)
}

// What is wrong with the lists in `root`, one message each.
export function problems(root: string): string[] {
  const lists = visibleLists(root)
  const found = leftOver(root, lists).map((path) => `${path} belongs to no public package. Run \`pnpm visible\` and commit it.`)
  for (const [path, text] of lists) {
    const old = existsSync(join(root, path)) ? read(join(root, path)) : ''
    if (old !== text) {
      const [before, after] = [old.split('\n'), text.split('\n')]
      found.push([
        `${path} is old. Run \`pnpm visible\` and commit it.`,
        ...before.filter((line) => !after.includes(line)).map((line) => `  - ${line}`),
        ...after.filter((line) => !before.includes(line)).map((line) => `  + ${line}`),
      ].join('\n'))
    }
    found.push(...unknown(path, text))
  }
  return found
}

function unknown(path: string, text: string): string[] {
  return text.split('\n').filter((line) => line.includes(`| ${UNKNOWN}`)).map((line) => `${path}: no single value for "${line}". Correct or add its row in the visible-values.txt next to the code.`)
}

// The build writes the type snapshot of a new entry point without failing, so a forgotten one shows only here.
export function missingTypes(root: string): string[] {
  const kept = new Set(execFileSync('git', ['ls-files', '-z', 'packages/*/__snapshots__/tsnapi/*'], { cwd: root }).toString().split('\0'))
  return files(root, 'packages/*/package.json').flatMap((path) => {
    const dir = dirname(path).slice(root.length + 1)
    const { private: hidden, exports = {} } = JSON.parse(read(path)) as Manifest
    return Object.entries(hidden ? {} : exports)
      // The others are native programs.
      .filter(([, target]) => typeof target !== 'string' || target.endsWith('.js'))
      .flatMap(([name]) => ['js', 'd.ts'].map((end) => `${dir}/__snapshots__/tsnapi/${name === '.' ? 'index' : name.slice(2)}.snapshot.${end}`))
      .filter((file) => !kept.has(file))
      .map((file) => `${file} is not in git: every entry point needs its types there.`)
  })
}

// A remark on every public package whose list or types differ from the commit `base` while
// no changeset added or changed since then names it. The working tree is the new state.
export function remark(root: string, base: string): string {
  const git = (...args: string[]): string => execFileSync('git', args, { cwd: root, encoding: 'utf8', maxBuffer: 1024 ** 3 })
  const old = new Set(git('ls-tree', '-r', '--name-only', '-z', base, '--', 'packages').split('\0'))
  // The folders of the public packages by name.
  const folders = (paths: string[], text: (path: string) => string): Map<string, string> => new Map(paths
    .map((path) => ({ dir: dirname(path), ...JSON.parse(text(path)) as Manifest }))
    .filter((manifest) => !manifest.private)
    .map(({ name, dir }) => [name, dir]))
  const before = folders([...old].filter((path) => /^packages\/[^/]+\/package\.json$/.test(path)), (path) => git('show', `${base}:${path}`))
  const after = folders(files(root, 'packages/*/package.json'), read)

  // The files, names and versions the changesets tool accepts. YAML needs quotes around a name that starts with an `@`.
  const isChangeset = (path: string): boolean => /^\.changeset\/(?:pre\/)?[^/.][^/]*\.md$/.test(path) && !/\/(?:[Rr][Ee][Aa][Dd][Mm][Ee]|AGENTS|CLAUDE|GEMINI)\.md$/.test(path)
  const named = new Set(git('diff', '--name-only', '--find-renames=100%', '--diff-filter=AM', '-z', base, '--', '.changeset/*.md').split('\0').filter(isChangeset).flatMap((path) => [...(/^---\n([\s\S]*?)\n---/.exec(read(join(root, path)).replaceAll('\r', ''))?.[1] ?? '').matchAll(/^(['"])([^'":\s]+)\1\s*:\s*['"]?(?:major|minor|patch|none)['"]?(?:\s+#.*|\s*)$/gm)]).map(([, , name]) => name!))
  // Packages of a fixed group are released together, so a changeset for one is enough.
  const { fixed = [] } = JSON.parse(read(join(root, '.changeset/config.json'))) as { fixed?: string[][] }
  const announced = (name: string): boolean => named.has(name) || fixed.some((group) => group.includes(name) && group.some((other) => named.has(other)))

  const promised = (text: string): string[] => text.replaceAll('\r', '').split(INTERNAL)[0]!.split('\n').filter((line) => line && !line.startsWith('#'))
  // Text of a PR must not end the code block it is shown in.
  const plain = (text: string): string => text.replace(/[^\w@./ -]/g, '?')

  const found: string[] = []
  for (const name of [...new Set([...before.keys(), ...after.keys()])].sort()) {
    if (announced(name))
      continue
    // A package that is new, or gone, has no folder on one side.
    const [from, to] = [`${before.get(name)}/__snapshots__`, join(after.get(name) ?? join(root, '.no-package'), '__snapshots__')]
    const was = (file: string): string => old.has(`${from}/${file}`) ? git('show', `${base}:${from}/${file}`) : ''
    const is = (file: string): string => existsSync(join(to, file)) ? read(join(to, file)) : ''
    const types = new Set([...globSync('tsnapi/**/*.snapshot.*', { cwd: to }), ...[...old].filter((file) => file.startsWith(`${from}/tsnapi/`)).map((file) => file.slice(from.length + 1))])
    const lines = [...types].sort().filter((file) => was(file) !== is(file)).map((file) => `  types: ${plain(file)}`)
    // A package that had no list yet has nothing to compare.
    if (!before.has(name) || old.has(`${from}/visible.txt`)) {
      const [gone, now] = [promised(was('visible.txt')), promised(is('visible.txt'))]
      lines.push(...gone.filter((line) => !now.includes(line)).map((line) => `- ${line}`), ...now.filter((line) => !gone.includes(line)).map((line) => `+ ${line}`))
    }
    if (lines.length > 0)
      found.push(`\`${plain(name)}\``, '', '```diff', ...lines, '```', '')
  }
  if (found.length === 0)
    return '### Nothing users can notice changed without a changeset\n'
  return ['### Users can notice a change that has no changeset', '', ...found, 'Only a remark, the job stays green. `pnpm changeset` adds one.', ''].join('\n')
}

if (import.meta.main) {
  const [command, base] = process.argv.slice(2)
  if (command === undefined) {
    write(ROOT).forEach((message) => console.error(message))
  } else if (command === 'check') {
    const found = [...problems(ROOT), ...missingTypes(ROOT)]
    found.forEach((message) => console.error(message))
    process.exitCode = found.length > 0 ? 1 : 0
  } else if (command === 'remark' && base) {
    const text = remark(ROOT, base)
    process.stdout.write(text)
    if (process.env['GITHUB_STEP_SUMMARY'])
      appendFileSync(process.env['GITHUB_STEP_SUMMARY'], text)
  } else {
    console.error('usage: visible.ts [check | remark <base commit>]')
    process.exitCode = 1
  }
}
