// SPDX-License-Identifier: GPL-3.0-or-later
//! Translate an OCI profile to classic BPF for the selected guest ABI.
//! No native syscalls or host seccomp state are involved.
use crate::Result;
use alloc::{collections::BTreeMap, format, string::String, vec, vec::Vec};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Seccomp {
    default_action: String,
    default_errno_ret: Option<u32>,
    #[serde(default)]
    architectures: Vec<String>,
    #[serde(default)]
    flags: Vec<String>,
    #[serde(default)]
    syscalls: Vec<Syscall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Syscall {
    names: Vec<String>,
    action: String,
    errno_ret: Option<u32>,
    #[serde(default)]
    args: Vec<Argument>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Argument {
    index: u32,
    value: u64,
    #[serde(default)]
    value_two: u64,
    op: Op,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
enum Op {
    #[serde(rename = "SCMP_CMP_NE")]
    Ne,
    #[serde(rename = "SCMP_CMP_LT")]
    Lt,
    #[serde(rename = "SCMP_CMP_LE")]
    Le,
    #[serde(rename = "SCMP_CMP_EQ")]
    Eq,
    #[serde(rename = "SCMP_CMP_GE")]
    Ge,
    #[serde(rename = "SCMP_CMP_GT")]
    Gt,
    #[serde(rename = "SCMP_CMP_MASKED_EQ")]
    MaskedEq,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abi {
    Aarch64,
    Amd64,
}

impl Abi {
    pub fn audit(self) -> u32 {
        match self {
            Self::Aarch64 => 0xc00000b7,
            Self::Amd64 => 0xc000003e,
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Aarch64 => "SCMP_ARCH_AARCH64",
            Self::Amd64 => "SCMP_ARCH_X86_64",
        }
    }
    fn inventory(self) -> BTreeMap<&'static str, Option<u32>> {
        // Known calls from other ABIs may be present in the same engine
        // profile. A typo, on the other hand, must not disable a deny rule.
        include_str!("syscalls.tsv")
            .lines()
            .map(|line| {
                let mut fields = line.split('\t');
                let name = fields.next().unwrap();
                let field = fields.nth(usize::from(self == Self::Amd64)).unwrap();
                (name, (field != "-").then(|| field.parse().unwrap()))
            })
            .collect()
    }
}

const LD: u16 = 0x20;
const AND: u16 = 0x54;
const JA: u16 = 0x05;
const EQ: u16 = 0x15;
const GT: u16 = 0x25;
const GE: u16 = 0x35;
const RET: u16 = 0x06;
const FAIL: u8 = u8::MAX;
const KILL: u32 = 0x80000000;

fn verdict(action: &str, errno: Option<u32>) -> Result<u32> {
    match action {
        "SCMP_ACT_KILL_PROCESS" => Ok(KILL),
        "SCMP_ACT_KILL_THREAD" | "SCMP_ACT_KILL" => Ok(0),
        "SCMP_ACT_TRAP" => Ok(0x00030000),
        "SCMP_ACT_ERRNO" if errno.unwrap_or(1) <= 4095 => Ok(0x00050000 | errno.unwrap_or(1)),
        "SCMP_ACT_ALLOW" => Ok(0x7fff0000),
        _ => Err(format!(
            "unsupported seccomp action or errno: {action} {errno:?}"
        )),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Instruction {
    pub code: u16,
    pub yes: u8,
    pub no: u8,
    pub value: u32,
}
fn ins(code: u16, value: u32) -> Instruction {
    branch(code, value, 0, 0)
}
fn branch(code: u16, value: u32, yes: u8, no: u8) -> Instruction {
    Instruction {
        code,
        value,
        yes,
        no,
    }
}

impl Argument {
    fn emit(&self, out: &mut Vec<Instruction>) {
        // seccomp_data has two 32-bit words per little-endian argument.
        // Compare the most significant word first, including for signed-looking
        // arguments. The seccomp argument ABI uses unsigned 64-bit integers.
        let low = 16 + 8 * self.index;
        let high = low + 4;
        let hi = (self.value >> 32) as u32;
        let lo = self.value as u32;
        use Op::*;
        out.push(ins(LD, high));
        match self.op {
            Eq | Ne => {
                out.push(branch(EQ, hi, 0, if self.op == Eq { FAIL } else { 2 }));
                out.push(ins(LD, low));
                out.push(if self.op == Eq {
                    branch(EQ, lo, 0, FAIL)
                } else {
                    branch(EQ, lo, FAIL, 0)
                });
            }
            MaskedEq => {
                out.push(ins(AND, hi));
                out.push(branch(EQ, (self.value_two >> 32) as u32, 0, FAIL));
                out.push(ins(LD, low));
                out.push(ins(AND, lo));
                out.push(branch(EQ, self.value_two as u32, 0, FAIL));
            }
            Lt | Le => {
                out.push(branch(GT, hi, FAIL, 0));
                out.push(branch(EQ, hi, 0, 2));
                out.push(ins(LD, low));
                out.push(branch(if self.op == Lt { GE } else { GT }, lo, FAIL, 0));
            }
            Gt | Ge => {
                out.push(branch(GT, hi, 3, 0));
                out.push(branch(EQ, hi, 0, FAIL));
                out.push(ins(LD, low));
                out.push(branch(if self.op == Gt { GT } else { GE }, lo, 0, FAIL));
            }
        }
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Case<'a> {
    args: &'a [Argument],
    action: u32,
}

impl Case<'_> {
    fn emit(&self, out: &mut Vec<Instruction>) -> Result<()> {
        let start = out.len();
        for a in self.args {
            a.emit(out);
        }
        let length = out.len() - start;
        for (i, op) in out[start..].iter_mut().enumerate() {
            let delta = u8::try_from(length - i)
                .map_err(|_| "seccomp predicate exceeds BPF branch range")?;
            if op.yes == FAIL {
                op.yes = delta;
            }
            if op.no == FAIL {
                op.no = delta;
            }
        }
        out.push(ins(RET, self.action));
        Ok(())
    }
}

type Range<'a> = (u32, Vec<Case<'a>>);

fn dispatch(ranges: &[Range<'_>], default: u32, out: &mut Vec<Instruction>) -> Result<()> {
    if ranges.len() == 1 {
        for case in &ranges[0].1 {
            case.emit(out)?;
            if case.args.is_empty() {
                return Ok(());
            }
        }
        out.push(ins(RET, default));
    } else {
        // An unconditional long jump avoids the 8-bit conditional branch
        // bound even for large multi-architecture profiles.
        let (left, right) = ranges.split_at(ranges.len() / 2);
        out.push(branch(GE, right[0].0, 0, 1));
        let jump = out.len();
        out.push(ins(JA, 0));
        dispatch(left, default, out)?;
        out[jump].value = (out.len() - jump - 1) as u32;
        dispatch(right, default, out)?;
    }
    if out.len() > 4096 {
        return Err("seccomp program exceeds BPF_MAXINSNS".into());
    }
    Ok(())
}

impl Seccomp {
    pub fn compile(&self, abi: Abi) -> Result<Vec<Instruction>> {
        if !self.architectures.is_empty()
            && !self
                .architectures
                .iter()
                .any(|s| s == abi.name() || s == "SCMP_ARCH_NATIVE")
        {
            return Err(format!("seccomp profile excludes {}", abi.name()));
        }
        if self
            .flags
            .iter()
            .any(|flag| flag != "SECCOMP_FILTER_FLAG_TSYNC")
        {
            return Err(format!("unsupported seccomp flags {:?}", self.flags));
        }
        let default = verdict(&self.default_action, self.default_errno_ret)?;
        let inventory = abi.inventory();
        let mut by_number = BTreeMap::<u32, Vec<Case>>::new();
        for rule in &self.syscalls {
            if rule.names.is_empty() || rule.args.iter().any(|a| a.index >= 6) {
                return Err("invalid seccomp rule names or argument index".into());
            }
            let action = verdict(&rule.action, rule.errno_ret)?;
            let case = Case {
                args: &rule.args,
                action,
            };
            for name in &rule.names {
                let nr = inventory
                    .get(name.as_str())
                    .ok_or_else(|| format!("unknown seccomp syscall {name}"))?;
                if let Some(nr) = nr {
                    let entries = by_number.entry(*nr).or_default();
                    if !entries.contains(&case) {
                        entries.push(case);
                    }
                }
            }
        }
        let mut ranges = Vec::new();
        let mut next = 0;
        for (nr, mut cases) in by_number {
            if nr != next {
                ranges.push((next, vec![]));
            }
            // When conditions overlap, prefer the most restrictive Linux
            // action, retaining profile order within one action class.
            cases.sort_by_key(|case| (case.action & 0xffff0000) as i32);
            if let Some(i) = cases.iter().position(|c| c.args.is_empty()) {
                cases.truncate(i + 1);
            }
            if ranges.last().is_none_or(|(_, prev)| *prev != cases) {
                ranges.push((nr, cases));
            }
            next = nr + 1;
        }
        ranges.push((next, vec![]));
        let mut code = vec![
            ins(LD, 4),
            branch(EQ, abi.audit(), 1, 0),
            ins(RET, KILL),
            ins(LD, 0),
        ];
        dispatch(&ranges, default, &mut code)?;
        Ok(code)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Independent execution of the small subset emitted above. The real
    // kernel verifier and interpreter are exercised by the Linux bundle tests.
    fn run(code: &[Instruction], arch: u32, nr: u32, arg: u64) -> u32 {
        let mut a = 0;
        let mut pc = 0;
        loop {
            let i = code[pc];
            pc += 1;
            match i.code {
                LD => {
                    a = match i.value {
                        0 => nr,
                        4 => arch,
                        16 => arg as u32,
                        20 => (arg >> 32) as u32,
                        _ => panic!("unexpected offset"),
                    }
                }
                AND => a &= i.value,
                JA => pc += i.value as usize,
                RET => return i.value,
                EQ | GT | GE => {
                    let yes = match i.code {
                        EQ => a == i.value,
                        GT => a > i.value,
                        _ => a >= i.value,
                    };
                    pc += usize::from(if yes { i.yes } else { i.no });
                }
                _ => panic!("unexpected instruction"),
            }
        }
    }

    #[test]
    fn dispatch_covers_native_abis_gaps_and_foreign_numbers() {
        let p: Seccomp = serde_json::from_value(json!({
            "defaultAction":"SCMP_ACT_ERRNO", "defaultErrnoRet":38,
            "syscalls":[{"action":"SCMP_ACT_ALLOW", "names":["read","write","socket","open","ioctl","chdir"]}]
        })).unwrap();
        for (abi, allowed) in [
            (Abi::Aarch64, &[63, 64, 198, 29, 49][..]),
            (Abi::Amd64, &[0, 1, 41, 2, 16, 80][..]),
        ] {
            let code = p.compile(abi).unwrap();
            for nr in (0..=500).chain([u32::MAX]) {
                let expected = if allowed.contains(&nr) {
                    0x7fff0000
                } else {
                    0x50026
                };
                assert_eq!(run(&code, abi.audit(), nr, 0), expected, "{abi:?} {nr}");
            }
            assert_eq!(run(&code, 0, allowed[0], 0), KILL);
        }
    }

    #[test]
    fn comparisons_preserve_all_argument_bits() {
        let value = 0x8765432112345678u64;
        for op in ["NE", "LT", "LE", "EQ", "GE", "GT", "MASKED_EQ"] {
            let p: Seccomp = serde_json::from_value(json!({
                "defaultAction":"SCMP_ACT_ALLOW",
                "syscalls":[{"action":"SCMP_ACT_ERRNO","errnoRet":13,
                    "names":["write"],"args":[{"index":0,"value":value,
                    "op":format!("SCMP_CMP_{op}"),"valueTwo":8}]}]
            }))
            .unwrap();
            let code = p.compile(Abi::Amd64).unwrap();
            for arg in [
                0,
                8,
                value - 1,
                value,
                value + 1,
                1 << 32,
                value - (1 << 32),
                value + (1 << 32),
                u64::MAX,
            ] {
                let matched = match op {
                    "NE" => arg != value,
                    "LT" => arg < value,
                    "LE" => arg <= value,
                    "EQ" => arg == value,
                    "GE" => arg >= value,
                    "GT" => arg > value,
                    _ => (arg & value) == 8,
                };
                assert_eq!(
                    run(&code, Abi::Amd64.audit(), 1, arg),
                    if matched { 0x5000d } else { 0x7fff0000 },
                    "{op} {arg:#x}"
                );
            }
        }
    }

    #[test]
    fn rejects_unknown_calls_invalid_index_and_unsupported_notifications() {
        for rule in [
            json!({"action":"SCMP_ACT_ERRNO","names":["open_no_such_call"]}),
            json!({"action":"SCMP_ACT_NOTIFY","names":["read"]}),
            json!({"action":"SCMP_ACT_ALLOW","names":["write"],"args":[{"index":6,"value":0,"op":"SCMP_CMP_NE"}]}),
        ] {
            let p: Seccomp =
                serde_json::from_value(json!({"defaultAction":"SCMP_ACT_ALLOW","syscalls":[rule]}))
                    .unwrap();
            assert!(p.compile(Abi::Aarch64).is_err());
        }
    }
}
