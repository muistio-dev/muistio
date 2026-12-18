/// Amounts are integer cents.
pub type Cents = i64;

pub fn format_eur(c: Cents) -> String {
    format!("{},{:02} EUR", c / 100, c % 100)
}
