import schplitt from '@schplitt/eslint-config'

export default schplitt({
  // internal/ holds gitignored local notes — keep the linter's markdown
  // formatter away from them.
  // native/ is the Rust crate; only Rust and one JS asset live there. Ignoring
  // the whole tree would leave `src/webtypes.js` — the sandbox runtime, and the
  // largest hand-written file in the project — unlinted, so it stays in scope
  // and only the build output is excluded.
  ignores: ['DESIGN.md', 'internal/**', 'crates/target/**', 'crates/vendor/**', 'findings/**', '.claude/**'],
}).overrideRules({
  'antfu/no-top-level-await': 'off',
  'jsdoc/require-param-description': 'off',
}).append({
  // The sandbox web runtime. Linted (it is the largest hand-written file here)
  // but two rules genuinely do not apply:
  //   - the file *is* one expression — it evaluates to a factory the Rust side
  //     calls with the native shells, so there is nothing to assign it to;
  //   - byte-level sequences like `out[p++] = 0xEF; out[p++] = 0xBF` read better
  //     on one line than spread over three.
  files: ['crates/core/src/webtypes.js'],
  rules: {
    'no-unused-expressions': 'off',
    'style/max-statements-per-line': 'off',
  },
}, {
  // A test that forgets to wait for a promise can fail without anyone noticing.
  files: ['**/tests/**/*.ts', '**/*.test.ts'],
  languageOptions: {
    parserOptions: {
      project: './tsconfig.tests.json',
      tsconfigRootDir: import.meta.dirname,
    },
  },
  rules: {
    '@typescript-eslint/no-floating-promises': ['error', { ignoreVoid: false }],
  },
})
