-- Earnings per share of a fourth quarter that no periodic report states (crate module `releases`):
-- `released`, read from the earnings release in filing_id; `estimated`, worked out from the year
-- and its other quarters, and stated nowhere.
DO $$
BEGIN
    IF NOT EXISTS (SELECT FROM pg_constraint
                    WHERE conrelid = 'fundamentals.period_value'::regclass AND conname = 'period_value_derived') THEN
        ALTER TABLE fundamentals.period_value
            DROP CONSTRAINT IF EXISTS period_value_derivation_check,
            ADD CONSTRAINT period_value_derived
                CHECK (derivation IN ('reported', 'subtracted', 'released', 'estimated'));
    END IF;
END $$;
