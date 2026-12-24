use std::cmp::Ordering;

/// ASCII case-insensitive natural order. Original spelling breaks ties only
/// after all number runs and letters compare equal.
pub fn natural_cmp(left: &str, right: &str) -> Ordering {
    let (mut a, mut b) = (left.as_bytes(), right.as_bytes());
    while let (Some((&x, xs)), Some((&y, ys))) = (a.split_first(), b.split_first()) {
        let order = if x.is_ascii_digit() && y.is_ascii_digit() {
            let lhs = number(&mut a);
            let rhs = number(&mut b);
            lhs.len().cmp(&rhs.len()).then_with(|| lhs.cmp(rhs))
        } else {
            a = xs;
            b = ys;
            x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase())
        };
        if !order.is_eq() {
            return order;
        }
    }
    a.len().cmp(&b.len()).then_with(|| left.cmp(right))
}

// Compare significant digits as slices so even very long numbers cannot overflow.
fn number<'a>(input: &mut &'a [u8]) -> &'a [u8] {
    let len = input
        .iter()
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    let (digits, rest) = input.split_at(len);
    *input = rest;
    let zeros = digits.iter().take_while(|&&byte| byte == b'0').count();
    &digits[zeros..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders_numbers_inside_names() {
        for (a, b) in [
            ("ch2", "ch10"),
            ("page_2.png", "page_10.png"),
            ("第2话", "第10话"),
            ("ch02p3", "CH2p10"),
            ("9".repeat(30).as_str(), "1".repeat(31).as_str()),
        ] {
            assert_eq!(natural_cmp(a, b), Ordering::Less);
            assert_eq!(natural_cmp(b, a), Ordering::Greater);
        }
    }

    #[test]
    fn resolves_equivalent_spellings_deterministically() {
        let mut names = ["a2", "A2", "a02", "a", "a0", ""];
        names.sort_unstable_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["", "a", "a0", "A2", "a02", "a2"]);
        assert_eq!(natural_cmp("a00", "a00"), Ordering::Equal);
    }
}
