-- Share splits: what a share count is multiplied by, and a per-share figure divided by, to be on
-- the share basis of the company's newest filing. Null for amounts of money. It follows from the
-- filings (crate module `splits`), so it changes for every earlier period with the next split.
ALTER TABLE fundamentals.period_value ADD COLUMN IF NOT EXISTS share_factor numeric CHECK (share_factor > 0);
