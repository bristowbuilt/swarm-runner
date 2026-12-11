### SQL Migrations
- Name files monotonically under `migrations/` (`0001_description.sql`) with unique numeric prefixes.
- Add a covering `CREATE INDEX` for every inline or table-level `FOREIGN KEY` column.
- Always use `TIMESTAMPTZ` (or `TIMESTAMP WITH TIME ZONE`), never bare `TIMESTAMP`.
- Guard every destructive `DROP` statement with `IF EXISTS`.
