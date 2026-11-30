-- Append-only corrections are neither income, expense nor repayment.
CREATE TABLE balance_adjustments (
 id TEXT PRIMARY KEY,
 account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE RESTRICT,
 date TEXT NOT NULL,
 reason TEXT NOT NULL CHECK(length(trim(reason)) BETWEEN 1 AND 200),
 amount INTEGER NOT NULL CHECK(typeof(amount)='integer' AND amount<>0),
 created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
CREATE INDEX balance_adjustments_account ON balance_adjustments(account_id,date);
CREATE TRIGGER balance_adjustment_validate BEFORE INSERT ON balance_adjustments
WHEN NOT EXISTS(SELECT 1 FROM balance_adjustments WHERE id=NEW.id) BEGIN
 SELECT CASE WHEN NOT EXISTS(SELECT 1 FROM accounts WHERE id=NEW.account_id AND type IN ('credit_card','loan')) THEN RAISE(ABORT,'Balance adjustments require a debt account.') END;
 SELECT CASE WHEN EXISTS(SELECT 1 FROM accounts WHERE id=NEW.account_id AND typeof(current_balance+NEW.amount)<>'integer') THEN RAISE(ABORT,'Adjusted balance is outside the supported range.') END;
END;
CREATE TRIGGER balance_adjustment_immutable BEFORE UPDATE ON balance_adjustments
WHEN OLD.id IS NOT NEW.id OR OLD.account_id IS NOT NEW.account_id OR OLD.date IS NOT NEW.date OR OLD.reason IS NOT NEW.reason OR OLD.amount IS NOT NEW.amount OR OLD.created_at IS NOT NEW.created_at
BEGIN SELECT RAISE(ABORT,'Balance adjustments are immutable. Record a new correction.'); END;
CREATE TRIGGER balance_adjustment_apply AFTER INSERT ON balance_adjustments BEGIN
 UPDATE accounts SET current_balance=current_balance+NEW.amount,updated_at=CURRENT_TIMESTAMP WHERE id=NEW.account_id;
 UPDATE reconciliations SET needs_review=1 WHERE account_id=NEW.account_id AND substr(completed_at,1,10)>=NEW.date;
 UPDATE card_statements SET needs_review=1 WHERE account_id=NEW.account_id AND end_date>=NEW.date;
 INSERT INTO cloud_sync_dirty(record_id) SELECT 'metadata:balance-adjustment:'||NEW.id WHERE EXISTS(SELECT 1 FROM cloud_sync_binding WHERE applying=0 AND full_enabled=1) ON CONFLICT(record_id) DO UPDATE SET revision=revision+1;
END;
