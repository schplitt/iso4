import type { Compilable, CompiledQuery, DatabaseConnection, Dialect, Driver, Generated, QueryResult } from 'kysely'
import type { SqlValueIn, QueryResult as SqlResult } from '../../../packages/iso4-sandbox/src/env-db'
import { Kysely, SqliteAdapter, SqliteIntrospector, SqliteQueryCompiler } from 'kysely'
import { answer, db } from './env'

// The whole adapter, and a call for a batch, which Kysely has none for.
const connection: DatabaseConnection = {
  async executeQuery<R>(query: CompiledQuery): Promise<QueryResult<R>> {
    const { rows, meta } = await db.query(query.sql, query.parameters as SqlValueIn[])
    return {
      rows: rows as R[],
      insertId: BigInt(meta.lastInsertRowid),
      numAffectedRows: BigInt(meta.changes),
    }
  },
  streamQuery() {
    throw new Error('env.db gives all rows at once')
  },
}

async function noTransaction(): Promise<void> {
  await db.transaction()
}

const driver: Driver = {
  init: async () => {},
  acquireConnection: async () => connection,
  beginTransaction: noTransaction,
  commitTransaction: noTransaction,
  rollbackTransaction: noTransaction,
  releaseConnection: async () => {},
  destroy: async () => {},
}

const dialect: Dialect = {
  createAdapter: () => new SqliteAdapter(),
  createDriver: () => driver,
  createIntrospector: (of) => new SqliteIntrospector(of),
  createQueryCompiler: () => new SqliteQueryCompiler(),
}

function batch(queries: Compilable[]): Promise<SqlResult[]> {
  return db.batch(queries.map((query) => {
    const { sql, parameters } = query.compile()
    return [sql, parameters as SqlValueIn[]]
  }))
}

interface Tables {
  users: { id: Generated<number>, name: string, score: number | null }
  posts: { id: Generated<number>, author: number, title: string }
}

const orm = new Kysely<Tables>({ dialect })

export async function f(): Promise<string> {
  await orm.schema.createTable('users')
    .addColumn('id', 'integer', (column) => column.primaryKey())
    .addColumn('name', 'text', (column) => column.notNull().unique())
    .addColumn('score', 'real')
    .execute()
  await orm.schema.createTable('posts')
    .addColumn('id', 'integer', (column) => column.primaryKey())
    .addColumn('author', 'integer', (column) => column.notNull().references('users.id'))
    .addColumn('title', 'text', (column) => column.notNull())
    .execute()

  const inserted = await orm.insertInto('users')
    .values([{ name: 'ada', score: 1.5 }, { name: 'bob', score: null }])
    .returningAll()
    .execute()
  const post = await orm.insertInto('posts').values({ author: 1, title: 'first' }).executeTakeFirstOrThrow()
  const updated = await orm.updateTable('users')
    .set((eb) => ({ score: eb('score', '+', 1) }))
    .where('name', '=', 'ada')
    .executeTakeFirstOrThrow()
  const one = await orm.selectFrom('users').selectAll().where('name', '=', 'ada').executeTakeFirst()
  const none = await orm.selectFrom('users').selectAll().where('id', '>', 99).executeTakeFirst()
  const joined = await orm.selectFrom('posts')
    .innerJoin('users', 'users.id', 'posts.author')
    .select(['users.name', 'posts.title'])
    .execute()

  const names = orm.selectFrom('users').select('name').orderBy('id')
  const [added, changed, all] = await batch([
    orm.insertInto('users').values({ name: 'cyd' }).returning('id'),
    orm.updateTable('users').set({ score: 0 }).where('name', '=', 'bob'),
    names,
  ])
  const failed = await batch([
    orm.insertInto('users').values({ name: 'dan' }),
    orm.insertInto('users').values({ name: 'ada' }),
  ]).then(() => 'saved', (error) => error.statement)
  const transaction = await orm.transaction().execute(async () => 'ran').catch((error) => error.code)

  return answer({
    inserted,
    post: Number(post.insertId),
    updated: Number(updated.numUpdatedRows),
    one,
    none: none === undefined,
    joined,
    added: added!.rows,
    changed: changed!.meta.changes,
    all: all!.rows,
    failed,
    transaction,
    names: await names.execute(),
  })
}
