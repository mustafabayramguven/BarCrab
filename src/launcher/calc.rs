//! Zero-dependency calculator for the Spotlight `=` mode (and auto-detected math).
//!
//! Grammar (recursive descent):
//! ```text
//! expr    := term (('+' | '-') term)*
//! term    := unary (('*' | '/' | '×' | '÷' | 'mod') unary | implicit-mul unary)*
//! unary   := ('-' | '+') unary | power
//! power   := postfix ('^' unary)?
//! postfix := primary ('%' | '!')*
//! primary := number | ident | ident '(' args ')' | '(' expr ')'
//! ```
//! `a + b%` means `a + a·b/100` (shop-style percent), `a * b%` means `a·b/100`.
//! A Turkish decimal comma (`1,5`) is accepted outside function argument lists.

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Ident(String),
    Op(char),
    LParen,
    RParen,
    Comma,
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    let mut depth_fn: Vec<bool> = Vec::new(); // per paren: is it a function-call paren?
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() || c == '_' {
            i += 1;
            continue;
        }
        if c.is_ascii_digit() || (c == '.' && chars.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let start = i;
            let mut s = String::new();
            let in_fn_args = depth_fn.last().copied().unwrap_or(false);
            while i < chars.len() {
                let d = chars[i];
                if d.is_ascii_digit() || d == '.' {
                    s.push(d);
                    i += 1;
                } else if d == ','
                    && !in_fn_args
                    && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit())
                    && !s.contains('.')
                {
                    s.push('.');
                    i += 1;
                } else if (d == 'e' || d == 'E') && !s.contains('e') {
                    let n1 = chars.get(i + 1).copied();
                    let n2 = chars.get(i + 2).copied();
                    let digit_next = n1.is_some_and(|n| n.is_ascii_digit());
                    let signed_next = n1.is_some_and(|n| n == '-' || n == '+')
                        && n2.is_some_and(|n| n.is_ascii_digit());
                    if !(digit_next || signed_next) {
                        break;
                    }
                    s.push('e');
                    i += 1;
                    if signed_next {
                        if let Some(sign) = n1 {
                            s.push(sign);
                        }
                        i += 1;
                    }
                } else {
                    break;
                }
            }
            let v: f64 = s.parse().map_err(|_| {
                let raw: String = chars[start..i.min(chars.len())].iter().collect();
                format!("geçersiz sayı: {raw}")
            })?;
            out.push(Tok::Num(v));
            continue;
        }
        if c.is_alphabetic() || c == 'π' {
            let mut s = String::new();
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == 'π') {
                s.push(chars[i]);
                i += 1;
            }
            out.push(Tok::Ident(s.to_lowercase()));
            continue;
        }
        match c {
            '+' | '-' | '*' | '/' | '^' | '%' | '!' | '×' | '÷' | '·' => {
                let op = match c {
                    '×' | '·' => '*',
                    '÷' => '/',
                    other => other,
                };
                // `**` → `^`
                if op == '*' && chars.get(i + 1) == Some(&'*') {
                    out.push(Tok::Op('^'));
                    i += 2;
                    continue;
                }
                out.push(Tok::Op(op));
            }
            '(' => {
                let is_fn = matches!(out.last(), Some(Tok::Ident(_)));
                depth_fn.push(is_fn);
                out.push(Tok::LParen);
            }
            ')' => {
                depth_fn.pop();
                out.push(Tok::RParen);
            }
            ',' | ';' => out.push(Tok::Comma),
            _ => return Err(format!("beklenmeyen karakter: {c}")),
        }
        i += 1;
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
struct Val {
    v: f64,
    pct: bool,
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        self.pos += 1;
        t
    }

    fn expr(&mut self) -> Result<Val, String> {
        self.depth += 1;
        if self.depth > 64 {
            return Err("ifade çok derin".into());
        }
        let mut lhs = self.term()?;
        while let Some(Tok::Op(op @ ('+' | '-'))) = self.peek().cloned() {
            self.next();
            let rhs = self.term()?;
            let r = if rhs.pct { lhs.v * rhs.v } else { rhs.v };
            lhs = Val {
                v: if op == '+' { lhs.v + r } else { lhs.v - r },
                pct: false,
            };
        }
        self.depth -= 1;
        Ok(lhs)
    }

    fn term(&mut self) -> Result<Val, String> {
        let mut lhs = self.unary()?;
        loop {
            match self.peek() {
                Some(Tok::Op('*')) | Some(Tok::Op('/')) => {
                    let Some(Tok::Op(op)) = self.next() else {
                        break;
                    };
                    let rhs = self.unary()?;
                    lhs = Val {
                        v: if op == '*' {
                            lhs.v * rhs.v
                        } else {
                            lhs.v / rhs.v
                        },
                        pct: false,
                    };
                }
                Some(Tok::Ident(id)) if id == "mod" => {
                    self.next();
                    let rhs = self.unary()?;
                    lhs = Val {
                        v: lhs.v.rem_euclid(rhs.v),
                        pct: false,
                    };
                }
                // Implicit multiplication: `2pi`, `3(4+1)`, `(1+1)(2)`
                Some(Tok::LParen) | Some(Tok::Num(_)) | Some(Tok::Ident(_)) => {
                    let rhs = self.power()?;
                    lhs = Val {
                        v: lhs.v * rhs.v,
                        pct: false,
                    };
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn power(&mut self) -> Result<Val, String> {
        let base = self.postfix()?;
        if matches!(self.peek(), Some(Tok::Op('^'))) {
            self.next();
            let exp = self.unary()?;
            return Ok(Val {
                v: base.v.powf(exp.v),
                pct: false,
            });
        }
        Ok(base)
    }

    fn unary(&mut self) -> Result<Val, String> {
        match self.peek() {
            Some(Tok::Op('-')) => {
                self.next();
                let v = self.unary()?;
                Ok(Val {
                    v: -v.v,
                    pct: v.pct,
                })
            }
            Some(Tok::Op('+')) => {
                self.next();
                self.unary()
            }
            _ => self.power(),
        }
    }

    fn postfix(&mut self) -> Result<Val, String> {
        let mut v = self.primary()?;
        loop {
            match self.peek() {
                Some(Tok::Op('%')) => {
                    self.next();
                    v = Val {
                        v: v.v / 100.0,
                        pct: true,
                    };
                }
                Some(Tok::Op('!')) => {
                    self.next();
                    if v.v < 0.0 || v.v.fract() != 0.0 || v.v > 170.0 {
                        return Err("faktöriyel sadece 0..170 tam sayılar için".into());
                    }
                    let mut acc = 1.0_f64;
                    let mut k = 2.0;
                    while k <= v.v {
                        acc *= k;
                        k += 1.0;
                    }
                    v = Val { v: acc, pct: false };
                }
                _ => break,
            }
        }
        Ok(v)
    }

    fn primary(&mut self) -> Result<Val, String> {
        match self.next() {
            Some(Tok::Num(n)) => Ok(Val { v: n, pct: false }),
            Some(Tok::LParen) => {
                let v = self.expr()?;
                match self.next() {
                    Some(Tok::RParen) => Ok(v),
                    _ => Err("kapanmamış parantez".into()),
                }
            }
            Some(Tok::Ident(id)) => {
                let constant = match id.as_str() {
                    "pi" | "π" => Some(std::f64::consts::PI),
                    "e" => Some(std::f64::consts::E),
                    "tau" => Some(std::f64::consts::TAU),
                    _ => None,
                };
                if let Some(c) = constant {
                    return Ok(Val { v: c, pct: false });
                }
                if !matches!(self.peek(), Some(Tok::LParen)) {
                    return Err(format!("bilinmeyen ad: {id}"));
                }
                self.next();
                let mut args = Vec::new();
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    loop {
                        args.push(self.expr()?.v);
                        match self.peek() {
                            Some(Tok::Comma) => {
                                self.next();
                            }
                            _ => break,
                        }
                    }
                }
                match self.next() {
                    Some(Tok::RParen) => {}
                    _ => return Err("kapanmamış parantez".into()),
                }
                let a = |i: usize| args.get(i).copied().unwrap_or(f64::NAN);
                let v = match (id.as_str(), args.len()) {
                    ("sqrt" | "karekok", 1) => a(0).sqrt(),
                    ("cbrt", 1) => a(0).cbrt(),
                    ("sin", 1) => a(0).sin(),
                    ("cos", 1) => a(0).cos(),
                    ("tan", 1) => a(0).tan(),
                    ("asin", 1) => a(0).asin(),
                    ("acos", 1) => a(0).acos(),
                    ("atan", 1) => a(0).atan(),
                    ("ln", 1) => a(0).ln(),
                    ("log", 1) => a(0).log10(),
                    ("log", 2) => a(0).log(a(1)),
                    ("log2", 1) => a(0).log2(),
                    ("exp", 1) => a(0).exp(),
                    ("abs", 1) => a(0).abs(),
                    ("round", 1) => a(0).round(),
                    ("floor", 1) => a(0).floor(),
                    ("ceil", 1) => a(0).ceil(),
                    ("pow", 2) => a(0).powf(a(1)),
                    ("min", n) if n >= 1 => args.iter().copied().fold(f64::INFINITY, f64::min),
                    ("max", n) if n >= 1 => args.iter().copied().fold(f64::NEG_INFINITY, f64::max),
                    _ => return Err(format!("bilinmeyen fonksiyon: {id}")),
                };
                Ok(Val { v, pct: false })
            }
            Some(t) => Err(format!("beklenmeyen: {t:?}")),
            None => Err("ifade eksik".into()),
        }
    }
}

/// Evaluate a math expression. `Err` carries a short Turkish message.
pub fn evaluate(src: &str) -> Result<f64, String> {
    let src = src.trim().trim_start_matches('=').trim();
    if src.is_empty() {
        return Err("ifade yaz".into());
    }
    if src.chars().count() > 256 {
        return Err("ifade çok uzun".into());
    }
    let toks = tokenize(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        depth: 0,
    };
    let v = p.expr()?;
    if p.pos < p.toks.len() {
        return Err("fazladan karakter".into());
    }
    if !v.v.is_finite() {
        return Err("tanımsız".into());
    }
    Ok(v.v)
}

/// Heuristic: does `query` look like math the user wants evaluated (without `=`)?
pub fn looks_like_math(query: &str) -> bool {
    let q = query.trim();
    if q.is_empty() || q.chars().count() > 120 {
        return false;
    }
    let has_digit = q.chars().any(|c| c.is_ascii_digit());
    let has_op = q
        .chars()
        .any(|c| matches!(c, '+' | '-' | '*' | '/' | '^' | '%' | '×' | '÷' | '(' | '!'))
        || q.starts_with("sqrt")
        || q.contains("pi");
    has_digit && has_op && evaluate(q).is_ok()
}

/// Format a result compactly (integers without decimals, otherwise ≤ 10 significant digits).
pub fn format_number(v: f64) -> String {
    if v == 0.0 {
        return "0".into();
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let abs = v.abs();
    if !(1e-6..1e15).contains(&abs) {
        return format!("{v:.6e}");
    }
    let digits = 10 - (abs.log10().floor() as i32 + 1).clamp(0, 10);
    let s = format!("{:.*}", digits.max(0) as usize, v);
    let s = if s.contains('.') {
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    } else {
        s
    };
    if s == "-0" {
        "0".into()
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eq(src: &str, want: f64) {
        let got = evaluate(src).unwrap_or_else(|e| panic!("{src}: {e}"));
        assert!((got - want).abs() < 1e-9, "{src} = {got}, want {want}");
    }

    #[test]
    fn arithmetic_precedence_and_percent() {
        eq("12 * 7 + 3", 87.0);
        eq("= 2 ^ 10", 1024.0);
        eq("2^3^2", 512.0);
        eq("-2^2", -4.0);
        eq("2450 * 18%", 441.0);
        eq("200 + 10%", 220.0);
        eq("200 - 25%", 150.0);
        eq("1,5 * 2", 3.0);
        eq("max(1,2,3) + min(4;5)", 7.0);
        eq("2pi", std::f64::consts::TAU);
        eq("3(4+1)", 15.0);
        eq("5!", 120.0);
        eq("10 mod 3", 1.0);
        eq("sqrt(2)^2", 2.0);
    }

    #[test]
    fn errors_are_reported_not_panicked() {
        for bad in ["", "(", "1 +", "foo(1)", "1/0", "2 $ 3", "171!", ")))((("] {
            assert!(evaluate(bad).is_err(), "{bad} should fail");
        }
        let deep = "(".repeat(500) + "1" + &")".repeat(500);
        assert!(evaluate(&deep).is_err());
    }

    #[test]
    fn math_detection_and_formatting() {
        assert!(looks_like_math("2+2"));
        assert!(!looks_like_math("firefox"));
        assert!(!looks_like_math("v0.1.8"));
        assert_eq!(format_number(std::f64::consts::SQRT_2), "1.414213562");
        assert_eq!(format_number(441.0), "441");
        assert_eq!(format_number(0.1 + 0.2), "0.3");
    }
}
