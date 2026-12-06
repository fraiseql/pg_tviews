# Error reference

Every error pg_tviews raises carries a SQLSTATE a client can catch
(`EXCEPTION WHEN undefined_object`, `WHEN sqlstate '42704'`), a one-line
message, and where it helps a DETAIL (the definition or query involved) and a
HINT (what to do). Internal errors keep `XX000`.

This page is generated from `src/error/` (`src/error/reference.rs`); a unit test
fails when it is out of date.

## Errors of pg_tviews functions

Placeholders stand for the values each message carries.

| SQLSTATE | Condition | Error | Message | Hint |
|---|---|---|---|---|
| `42704` | `undefined_object` | `TviewNotFound` | TVIEW &lt;tview&gt; does not exist | SELECT schema, name, entity FROM tviews.registry lists the TVIEWs; name one by its entity, tv_&lt;entity&gt; or schema.tv_&lt;entity&gt;. |
| `42P07` | `duplicate_table` | `RelationExists` | TVIEW &lt;name&gt; already exists | pg_tviews_create_or_replace() changes an existing TVIEW. |
| `42710` | `duplicate_object` | `TypenameTaken` | GraphQL type name "&lt;typename&gt;" is already the type of tv_&lt;entity&gt;'s rows | Name this TVIEW's type with the typename option, or rename the other one's. |
| `22023` | `invalid_parameter_value` | `InvalidInput` | Invalid input for parameter '&lt;parameter&gt;': &lt;reason&gt; |  |
| `0A000` | `feature_not_supported` | `DefinitionRefused` | &lt;reason&gt; |  |
| `42P16` | `invalid_table_definition` | `RowSecurity` | row security applies to role &lt;role&gt; on table &lt;table&gt;, which tv_&lt;entity&gt; reads | The roles a TVIEW reads its tables as must be exempt from row security on them: make the TVIEW's owner the owner of those tables, and do not set them to FORCE ROW LEVEL SECURITY. |
| `39P01` | `e_r_i_e_trigger_protocol_violated` | `TriggerMisused` | &lt;reason&gt; |  |
| `42804` | `datatype_mismatch` | `KeyTypeRefused` | &lt;column&gt; is &lt;type&gt;: a TVIEW's pk_&lt;entity&gt; must be an integer key (smallint, integer or bigint) | Key the rows on an integer column, and keep a uuid key in the id column. |
| `42809` | `wrong_object_type` | `ColumnDdlRefused` | &lt;statement&gt; on TVIEW &lt;table&gt; is refused: a TVIEW's columns are its definition's | Change the definition with tviews.pg_tviews_create_or_replace(): the table follows it. |
| `42939` | `reserved_name` | `IndexNameReserved` | index name &lt;index&gt; on TVIEW &lt;table&gt; is reserved for pg_tviews' own index | Give the index another name. pg_tviews creates its own indexes on a TVIEW (tviews.registry.managed_indexes lists them). |
| `42501` | `insufficient_privilege` | `PermissionDenied` | &lt;reason&gt; |  |
| `42P13` | `invalid_function_definition` | `FunctionSearchPath` | &lt;function&gt; sets search_path = &lt;search_path&gt;: a TVIEW's refresh runs it as the TVIEW's owner, in the writer's session, where a search_path not ending in pg_temp looks up the writer's temporary relations and types first | ALTER FUNCTION &lt;function&gt; SET search_path = &lt;search_path, pg_temp&gt; |
| `42P17` | `invalid_object_definition` | `DependencyCycle` | relations would read each other in a cycle: &lt;relation&gt;, &lt;relation&gt; |  |
| `54001` | `statement_too_complex` | `DepthExceeded` | dependency depth 11 exceeds the maximum of 10 | Flatten the views the TVIEW reads. |
| `42601` | `syntax_error` | `InvalidSelectStatement` | Invalid SELECT statement: &lt;reason&gt; |  |
| `42703` | `undefined_column` | `RequiredColumnMissing` | Required column '&lt;column&gt;' missing in &lt;context&gt; |  |
| `54000` | `program_limit_exceeded` | `RefreshLimit` | refreshing &lt;table&gt; &lt;how&gt; would write 10001 rows in one statement (max_refresh_rows = 10000) | Don't embed this entity in &lt;table&gt;, batch the change offline, or make it after pg_tviews_suspend_triggers(), as a role granted it: the TVIEWs it changed are then rebuilt once, at resume or commit. |
| `55000` | `object_not_in_prerequisite_state` | `WrongState` | &lt;reason&gt; |  |
| `55000` | `object_not_in_prerequisite_state` | `TviewInvalid` | &lt;table&gt; is invalid: &lt;reasons&gt;; its rows are not served until it is repaired | To repair it, &lt;repair&gt;. tviews.registry lists each TVIEW's marks (column invalid). |
| `25000` | `invalid_transaction_state` | `PrepareRefused` | cannot PREPARE TRANSACTION: it refilled the reset UNLOGGED TVIEW &lt;table&gt;, and every writer of it would wait for COMMIT PREPARED | Refill it in a transaction of its own first (any write to a table it reads), then run the work to prepare. |
| `21000` | `cardinality_violation` | `DuplicateKey` | TVIEW &lt;table&gt;: its backing view returned multiple rows for &lt;key column&gt;=&lt;key&gt; | A key names one row. Aggregate the rows of a table joined by a column that is not a key of it (jsonb_agg in a subquery), make UNION branches' keys disjoint (a sign or an offset per branch), or keep one row per key with DISTINCT ON, ordered by preference. |
| `XX000` | `internal_error` | `CatalogError` | Catalog operation '&lt;operation&gt;' failed: &lt;error&gt; | tviews.pg_tviews_reregister(name) re-derives a TVIEW's metadata. |
| `XX000` | `internal_error` | `SpiError` | SPI query failed: &lt;error&gt; |  |
| `XX000` | `internal_error` | `SerializationError` | Serialization error: &lt;message&gt; | tviews.pg_tviews_reregister(name) re-derives a TVIEW's metadata. |

## Errors raised by triggers, hooks and the commit

| SQLSTATE | Condition | When |
|---|---|---|
| `42P01` | `undefined_table` | A restore loads a TVIEW's catalog row before a table its plan reads: restore the tables first. |
| `42703` | `undefined_column` | A restore loads a TVIEW's catalog row whose plan reads a column the restored table lacks. |
| `XX001` | `data_corrupted` | A restored TVIEW's plan numbers a column it does not name, or has a path from a table it maps no write of: `pg_tviews_reregister(entity)` re-derives it. |
| `0A000` | `feature_not_supported` | A transaction at `REPEATABLE READ` or `SERIALIZABLE` writes to a table a TVIEW reads, or refreshes or rebuilds TVIEWs: writers run at `READ COMMITTED` (ADR 0207). Nothing was written. Reads of TVIEWs work at any level. |
| `21000` | `cardinality_violation` | PostgreSQL's `ON CONFLICT DO UPDATE command cannot affect row a second time` from a refresh's upsert: seen once under the concurrency fuzzer, never reproduced (#278). A key the source of a TVIEW whose key may repeat returns twice is reported as `DuplicateKey` instead, and any other TVIEW's definition rules a second row out, so this message means a row written twice in one command. Retry the transaction, and report it: test builds log what conflicted (`pg_tviews.test_diag_21000`). |
| `55000` | `object_not_in_prerequisite_state` | A transaction commits with refresh work still queued (a missing or disabled flush trigger), or commits implicitly (several statements in one query string, a `COMMIT` inside a procedure) after writes made while refresh was suspended: the commit fails. Call `pg_tviews_resume_triggers()` before committing. |
| `55000` | `object_not_in_prerequisite_state` | An `INSERT`, `UPDATE`, `DELETE` or `TRUNCATE` of a TVIEW's table from outside pg_tviews, its owner's included: pg_tviews is the only writer of `tv_*`. The owner's `TRUNCATE` is allowed, followed by `pg_tviews_refresh()`. A data-only restore leaves out the TVIEW tables' data, which is refilled; a session in `session_replication_role = replica` bypasses the guard, as every ordinary trigger. |
| `55000` | `object_not_in_prerequisite_state` | The library's catalog revision does not match the installed extension, or cannot be read: run `ALTER EXTENSION pg_tviews UPDATE` (the hint names the fix). Also: the library is not in `shared_preload_libraries`. |
| `42883` | `undefined_function` | A catalog not yet updated calls a function this release removed: run `ALTER EXTENSION pg_tviews UPDATE`. |
| `42501` | `insufficient_privilege` | The caller neither owns the TVIEW (or is a member of its owner) nor owns the extension. |
| `0A000` | `feature_not_supported` | A `CREATE TABLE tv_* AS` form pg_tviews cannot make a TVIEW of: `SELECT … INTO`, `EXPLAIN`, `EXECUTE`, `WITH NO DATA`, a temporary table, a column list, `TABLESPACE`, `USING`, a storage parameter other than `fillfactor` and `toast_tuple_target`, a query with parameters. |
| `42P07` | `duplicate_table` | `CREATE TABLE tv_* AS` names a TVIEW that already exists. |
| `22023` | `invalid_parameter_value` | Under `uncascaded_policy = 'error'`: a table whose writes no cascade maps to the TVIEW's keys, a function that reads tables not declared in `function_reads`, or a definition reading the time without `time_refresh`. Under `warn` the same is a WARNING (01000). |
