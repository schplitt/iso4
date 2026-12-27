export function amount(count: number): 'many' | 'one' {
  return count > 1 ? 'many' : 'one'
}
