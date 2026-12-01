use super::StoredRecord;
use crate::{crypto, Error, ItemRef, ReplicaStore, Result};
use rusqlite::{params, OptionalExtension};
use sinomo_api::vault::records::{AuditEvent, RecordOutcome, RecordReceipt, ReceiptEvidence};
use sinomo_core::Id;
use zeroize::Zeroizing;

impl ReplicaStore {
    fn record_db(&self) -> Result<rusqlite::Connection> {
        let db = self.connect(false)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS record_receipts (
            seq INTEGER PRIMARY KEY, receipt TEXT NOT NULL UNIQUE, item TEXT NOT NULL,
            terminal INTEGER NOT NULL, sealed BLOB NOT NULL
        ); CREATE INDEX IF NOT EXISTS record_receipts_item ON record_receipts(item,seq);",
        )?;
        Ok(db)
    }
    fn seal_record(&self, record: &StoredRecord) -> Result<Vec<u8>> {
        let raw = Zeroizing::new(serde_json::to_vec(record).map_err(|_| Error::Invalid)?);
        crypto::seal(
            self.storage_key()?,
            &record_aad(&record.receipt.receipt),
            &raw,
        )
    }
    fn open_record(&self, receipt: &Id, bytes: &[u8]) -> Result<StoredRecord> {
        let raw = crypto::open(self.storage_key()?, &record_aad(receipt), bytes)?;
        let record: StoredRecord = serde_json::from_slice(&raw).map_err(|_| Error::Crypto)?;
        if &record.receipt.receipt != receipt {
            return Err(Error::Crypto);
        }
        Ok(record)
    }
    pub(super) fn begin_record(&self, record: &StoredRecord) -> Result<()> {
        let n = self.record_db()?.execute(
            "INSERT OR IGNORE INTO record_receipts(receipt,item,terminal,sealed) VALUES(?1,?2,0,?3)",
            params![record.receipt.receipt.as_str(), record.reference.encode(), self.seal_record(record)?],
        )?;
        if n != 1 {
            return Err(Error::RecordUnknown(record.receipt.receipt.clone()));
        }
        Ok(())
    }
    pub(super) fn stored_record(&self, r: &ItemRef, receipt: &Id) -> Result<Option<StoredRecord>> {
        let data = self
            .record_db()?
            .query_row(
                "SELECT sealed FROM record_receipts WHERE receipt=?1 AND item=?2",
                params![receipt.as_str(), r.encode()],
                |q| q.get::<_, Vec<u8>>(0),
            )
            .optional()?;
        data.map(|v| self.open_record(receipt, &v)).transpose()
    }
    pub(super) fn finish_record(
        &self,
        record: &mut StoredRecord,
        outcome: RecordOutcome,
        evidence: ReceiptEvidence,
    ) -> Result<RecordReceipt> {
        if outcome == RecordOutcome::Unknown {
            return Ok(record.receipt.clone());
        }
        record.receipt.outcome = outcome;
        record.receipt.evidence = Some(evidence);
        record.updated = crate::audit::now();
        let mut db = self.record_db()?;
        let tx = db.transaction()?;
        let changed = tx.execute(
            "UPDATE record_receipts SET terminal=1, sealed=?1, seq=(SELECT MAX(seq)+1 FROM record_receipts)
             WHERE receipt=?2 AND terminal=0",
            params![self.seal_record(record)?, record.receipt.receipt.as_str()],
        )?;
        // Keep unresolved evidence through restarts, alongside the most recent terminal receipts.
        tx.execute(
            "DELETE FROM record_receipts WHERE seq IN
             (SELECT seq FROM record_receipts WHERE terminal=1 ORDER BY seq DESC LIMIT -1 OFFSET 256)",
            [],
        )?;
        tx.commit()?;
        if changed == 1 {
            return Ok(record.receipt.clone());
        }
        self.stored_record(&record.reference, &record.receipt.receipt)?
            .map(|r| r.receipt)
            .ok_or(Error::Stale)
    }
    pub(crate) fn recent_records(&self, r: &ItemRef) -> Result<Vec<AuditEvent>> {
        let db = self.record_db()?;
        let mut q = db.prepare(
            "SELECT receipt,sealed FROM record_receipts WHERE item=?1 ORDER BY seq DESC LIMIT 256",
        )?;
        let mut out = vec![];
        for row in q.query_map([r.encode()], |q| {
            Ok((q.get::<_, String>(0)?, q.get::<_, Vec<u8>>(1)?))
        })? {
            let (id, bytes) = row?;
            let record = self.open_record(&Id::new(id).map_err(|_| Error::Invalid)?, &bytes)?;
            if record.reference != *r {
                return Err(Error::Crypto);
            }
            let outcome = match record.receipt.outcome {
                RecordOutcome::Unknown => "unknown",
                RecordOutcome::Completed => "completed",
                RecordOutcome::NotApplied => "not_applied",
            };
            out.push(AuditEvent {
                time: record.updated,
                reference: record.reference,
                origin: record.origin,
                executor: record.executor,
                workload: record.workload,
                operation: record.operation,
                outcome: outcome.into(),
                invocation: record.receipt.receipt,
                recipient_receipt: true,
            });
        }
        Ok(out)
    }
}
fn record_aad(receipt: &Id) -> Vec<u8> {
    format!("sinomo.vault.private-receipt.v1/{receipt}").into_bytes()
}
