/**
 * The types of `env.db` in code that is prepared with a database. Internal: no
 * option of this package gives code a database, so nothing exports them yet.
 * `DESIGN.md` §18.6.
 */

/**
 * What a statement can be given for a `?`. A boolean becomes 0 or 1.
 */
export type SqlValueIn = null | number | string | boolean | bigint | Uint8Array

export type SqlValueOut = null | number | string | Uint8Array

export interface QueryResult {
  /**
   * The names of the columns, equal ones included.
   */
  columns: string[]
  /**
   * One array per row, in the order of `columns`.
   */
  raw: SqlValueOut[][]
  /**
   * One object per row, built when it is first read. The last of equal names wins.
   */
  rows: Record<string, SqlValueOut>[]
  meta: {
    /**
     * Rows the statement itself inserted, changed or deleted.
     */
    changes: number
    /**
     * 0 if the statement itself inserted nothing.
     */
    lastInsertRowid: number
    /**
     * At least this many rows were read.
     */
    rowsRead: number
    /**
     * `changes` and what triggers and foreign keys changed.
     */
    rowsWritten: number
    /**
     * In whole milliseconds; of a batch, the time of all its statements.
     */
    durationMs: number
  }
}

export interface EnvDatabase {
  /**
   * Runs one statement.
   */
  query: (sql: string, params?: SqlValueIn[]) => Promise<QueryResult>
  /**
   * Runs the statements as one save: all of it is there or nothing. The error of
   * a statement has its place in the list as `statement`.
   */
  batch: (statements: [sql: string, params?: SqlValueIn[]][]) => Promise<QueryResult[]>
  /**
   * Runs all statements of a text as one save, without parameters and rows.
   */
  exec: (sql: string) => Promise<void>
  /**
   * Not supported: always fails with `ERR_DB_TRANSACTION_UNSUPPORTED`.
   */
  transaction: (...args: unknown[]) => Promise<never>
}
