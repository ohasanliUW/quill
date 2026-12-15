//! The transfer codes of the simulated program. Quill gives codes no meaning;
//! these are this program's own, written down once and kept stable.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Code {
    Ach,
    CardSale,
    CardRefund,
    CardChargeback,
    LoanCapture,
    LoanRefund,
    LoanDownpayment,
    LoanDownpaymentRefund,
    LoanAdjustment,
    // The card-bnpl program's codes, as suggested in docs/card-bnpl.md.
    LoanAuthorization,
    Draw,
    OvercaptureDraw,
    LoanCancel,
    FundingCash,
    CardSpend,
    CardCashOut,
    NetworkSale,
    NetworkRefund,
    Interchange,
    TreasuryControl,
    TreasuryFunding,
    Recovery,
    WriteOff,
    Bai2,
}

impl Code {
    pub const ALL: [Self; 9] = [
        Self::Ach,
        Self::CardSale,
        Self::CardRefund,
        Self::CardChargeback,
        Self::LoanCapture,
        Self::LoanRefund,
        Self::LoanDownpayment,
        Self::LoanDownpaymentRefund,
        Self::LoanAdjustment,
    ];

    /// The codes of the card-bnpl program.
    pub const CARD_BNPL: [Self; 15] = [
        Self::LoanAuthorization,
        Self::Draw,
        Self::OvercaptureDraw,
        Self::LoanCancel,
        Self::FundingCash,
        Self::CardSpend,
        Self::CardCashOut,
        Self::NetworkSale,
        Self::NetworkRefund,
        Self::Interchange,
        Self::TreasuryControl,
        Self::TreasuryFunding,
        Self::Recovery,
        Self::WriteOff,
        Self::Bai2,
    ];

    /// The `code` of the transfer.
    pub const fn number(self) -> u16 {
        match self {
            Self::Ach => 1,
            Self::CardSale => 2,
            Self::CardRefund => 3,
            Self::CardChargeback => 4,
            Self::LoanCapture => 5,
            Self::LoanRefund => 6,
            Self::LoanDownpayment => 7,
            Self::LoanDownpaymentRefund => 8,
            Self::LoanAdjustment => 9,
            Self::LoanAuthorization => 10,
            Self::Draw => 11,
            Self::OvercaptureDraw => 12,
            Self::LoanCancel => 13,
            Self::FundingCash => 20,
            Self::CardSpend => 21,
            Self::CardCashOut => 22,
            Self::NetworkSale => 30,
            Self::NetworkRefund => 31,
            Self::Interchange => 32,
            Self::TreasuryControl => 40,
            Self::TreasuryFunding => 41,
            Self::Recovery => 50,
            Self::WriteOff => 51,
            Self::Bai2 => 60,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Ach => "ACH",
            Self::CardSale => "CARD SALE",
            Self::CardRefund => "CARD REFUND",
            Self::CardChargeback => "CARD CHARGEBACK",
            Self::LoanCapture => "LOAN CAPTURE",
            Self::LoanRefund => "LOAN REFUND",
            Self::LoanDownpayment => "LOAN DOWNPAYMENT",
            Self::LoanDownpaymentRefund => "LOAN DOWNPAYMENT REFUND",
            Self::LoanAdjustment => "LOAN ADJUSTMENT",
            Self::LoanAuthorization => "LOAN AUTHORIZATION",
            Self::Draw => "DRAW",
            Self::OvercaptureDraw => "OVERCAPTURE DRAW",
            Self::LoanCancel => "LOAN CANCEL",
            Self::FundingCash => "FUNDING CASH",
            Self::CardSpend => "CARD SPEND",
            Self::CardCashOut => "CARD CASH OUT",
            Self::NetworkSale => "NETWORK SALE",
            Self::NetworkRefund => "NETWORK REFUND",
            Self::Interchange => "INTERCHANGE",
            Self::TreasuryControl => "TREASURY CONTROL",
            Self::TreasuryFunding => "TREASURY FUNDING",
            Self::Recovery => "RECOVERY",
            Self::WriteOff => "WRITE OFF",
            Self::Bai2 => "BAI2",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_distinct_and_clear_of_the_servers_own() {
        let mut numbers: Vec<u16> = Code::ALL.iter().map(|c| c.number()).collect();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), Code::ALL.len());
        // Quill reserves 1001 to 1003 for freezes, sweeps and closures.
        assert!(numbers.iter().all(|n| !(1001..=1003).contains(n)));
    }

    #[test]
    fn the_card_bnpl_codes_are_distinct_and_clear_of_the_servers_own() {
        let mut numbers: Vec<u16> = Code::CARD_BNPL.iter().map(|c| c.number()).collect();
        numbers.sort_unstable();
        numbers.dedup();
        assert_eq!(numbers.len(), Code::CARD_BNPL.len());
        assert!(numbers.iter().all(|n| !(1001..=1003).contains(n)));
    }
}
