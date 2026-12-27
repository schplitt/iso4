import type { QueryResult } from '../../../packages/iso4-sandbox/src/env-db'
import { eq, gt, sql } from 'drizzle-orm'
import { integer, real, sqliteTable, text } from 'drizzle-orm/sqlite-core'
import { drizzle } from 'drizzle-orm/sqlite-proxy'
import { answer, db } from './env'

// The whole adapter: Drizzle wants the values of a row in order, and for `get`
// one row in place of a list.
function rowsOf(result: QueryResult, method: string): { rows: any } {
  return { rows: method === 'get' ? result.raw[0] : result.raw }
}

const orm = drizzle(
  async (query, params, method) => rowsOf(await db.query(query, params), method),
  async (batch: { sql: string, params: any[], method: string }[]) => {
    const results = await db.batch(batch.map(({ sql, params }) => [sql, params]))
    return results.map((result, i) => rowsOf(result, batch[i]!.method))
  },
)

const users = sqliteTable('users', {
  id: integer().primaryKey(),
  name: text().notNull().unique(),
  score: real(),
  active: integer({ mode: 'boolean' }).notNull().default(true),
  tags: text({ mode: 'json' }).$type<string[]>(),
})
const posts = sqliteTable('posts', {
  id: integer().primaryKey(),
  author: integer().notNull().references(() => users.id),
  title: text().notNull(),
})

export async function f(): Promise<string> {
  await db.exec(`
    CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, score REAL,
      active INTEGER NOT NULL DEFAULT 1, tags TEXT);
    CREATE TABLE posts (id INTEGER PRIMARY KEY, author INTEGER NOT NULL REFERENCES users (id),
      title TEXT NOT NULL);
  `)

  const inserted = await orm.insert(users).values([
    { name: 'ada', score: 1.5, tags: ['a', 'b'] },
    { name: 'bob', active: false },
  ]).returning()
  await orm.insert(posts).values({ author: 1, title: 'first' })
  const updated = await orm.update(users).set({ score: sql`${users.score} + 1` }).where(eq(users.name, 'ada')).returning({ score: users.score })
  const one = await orm.select().from(users).where(eq(users.name, 'bob')).get()
  const none = await orm.select().from(users).where(gt(users.id, 99)).get()
  const joined = await orm.select({ name: users.name, title: posts.title }).from(posts).innerJoin(users, eq(posts.author, users.id))

  const [added, , all] = await orm.batch([
    orm.insert(users).values({ name: 'cyd' }).returning({ id: users.id }),
    orm.update(users).set({ active: true }).where(eq(users.name, 'bob')),
    orm.select({ name: users.name, active: users.active }).from(users).orderBy(users.id),
  ])
  const failed = await orm.batch([
    orm.insert(users).values({ name: 'dan' }),
    orm.insert(users).values({ name: 'ada' }),
  ]).then(() => 'saved', () => 'failed')
  const names = await orm.select({ name: users.name }).from(users).orderBy(users.id)

  return answer({ inserted, updated, one, none: none === undefined, joined, added, all, failed, names })
}
