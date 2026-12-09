# CSV reading: quoted fields with commas, quotes and line breaks, CRLF line
# endings, long lines, and columns the query does not read.

query csv_first_column_only
SELECT id FROM messy ORDER BY id

query csv_skip_quoted_newline
SELECT id, name FROM messy ORDER BY id

query csv_all_columns
SELECT * FROM messy ORDER BY id

query csv_last_column
SELECT amount FROM messy ORDER BY amount NULLS FIRST

query csv_count
SELECT count(*), count(note), count(name) FROM messy

query csv_filter_first
SELECT id, note FROM messy WHERE amount > 15 AND name <> 'last' ORDER BY id

query csv_filter_nullable
SELECT id FROM messy WHERE note IS NULL OR amount IS NULL ORDER BY id

query csv_lengths
SELECT id, length(name), length(note) FROM messy ORDER BY id
