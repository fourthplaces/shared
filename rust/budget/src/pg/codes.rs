//! The text codes the Postgres half writes and reads back: a column's kind or state, and the
//! `o_outcome` each hot function answers with. Each family is one `code_enum!`, so its spelling
//! is written once and parsed through `ALL`; the SQL CHECKs in the baseline are the database's side
//! of the same lists.

use crate::engine::{Ended, Returned};

code_enum! {
    /// `budget.reservation_charge.charge_kind`: the view's one derivation of a charge. `Held` is
    /// the view's word for an open row; the table's own `charge` column never holds it.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ChargeKind {
        Held => "held",
        Unknown => "unknown",
        Stated => "stated",
        Unclaimed => "unclaimed",
        Voided => "voided",
        Replayed => "replayed",
    }
}

code_enum! {
    /// `budget.payer.day_cap_kind`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum CapKind {
        Limited => "limited",
        Unmetered => "unmetered",
    }
}

code_enum! {
    /// `budget.payer.use_kind`: how a payer may be spent from.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum UseKind {
        Metered => "metered",
        Ambient => "ambient",
    }
}

code_enum! {
    /// `budget.meter.opened_by`: which lifetime a row has. Fixed when the row is opened.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum OpenedBy {
        Callback => "callback",
        Named => "named",
    }
}

code_enum! {
    /// `budget.meter.state` (the reason is its own column: `SealReason`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum StateCol {
        Open => "open",
        Sealed => "sealed",
    }
}

code_enum! {
    /// `budget.reservation.ended`: how a call ended. `Ended` nests (`Returned` has two); this is
    /// its flat column spelling.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum EndedCol {
        Ok => "ok",
        Err => "err",
        Lost => "lost",
    }
}

impl EndedCol {
    pub(super) fn of(e: Ended) -> EndedCol {
        match e {
            Ended::Returned(Returned::Ok) => EndedCol::Ok,
            Ended::Returned(Returned::Err) => EndedCol::Err,
            Ended::Lost => EndedCol::Lost,
        }
    }

    pub(super) fn ended(self) -> Ended {
        match self {
            EndedCol::Ok => Ended::Returned(Returned::Ok),
            EndedCol::Err => Ended::Returned(Returned::Err),
            EndedCol::Lost => Ended::Lost,
        }
    }
}

code_enum! {
    /// `budget.reserve(..).o_outcome`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum ReserveOutcome {
        Admitted => "admitted",
        Replayed => "replayed",
        OwnedElsewhere => "owned_elsewhere",
        UnknownPayer => "unknown_payer",
        UnknownMeter => "unknown_meter",
        Sealed => "sealed",
        Exhausted => "exhausted",
    }
}

code_enum! {
    /// `budget.room_for(..).outcome`: what the admission decision says. `Sealed` and `Exhausted` are spelled as `reserve` spells them;
    /// `Ok` is the one a reserve acts on and never reports.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum VerdictOutcome {
        Ok => "ok",
        Sealed => "sealed",
        Exhausted => "exhausted",
        UnknownPayer => "unknown_payer",
        UnknownMeter => "unknown_meter",
    }
}

code_enum! {
    /// `budget.settle(..).o_outcome`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum SettleOutcome {
        Closed => "closed",
        ClosedUnknown => "closed_unknown",
        Corrected => "corrected",
        Already => "already",
        AlreadyUnknown => "already_unknown",
        Conflict => "conflict",
        UnknownReservation => "unknown_reservation",
    }
}

code_enum! {
    /// `budget.void(..).o_outcome`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum VoidOutcome {
        Released => "released",
        Tombstoned => "tombstoned",
        Already => "already",
        NotYours => "not_yours",
    }
}

code_enum! {
    /// `budget.line.state`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum LineCol {
        SetAside => "set_aside",
        Billed => "billed",
        Released => "released",
    }
}

code_enum! {
    /// Which table a row of a statement page came from, and for a transfer which wallet of its receipt the page reads: the page merges three tables.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum EntryKind {
        Line => "line",
        TopUp => "top_up",
        TransferOut => "transfer_out",
        TransferIn => "transfer_in",
    }
}
