import process from 'node:process'
export function check(kind: string): void {
  if (kind !== 'bad')
    return
  process.stderr.write('cannot use this')
  throw new Error('not usable')
}
