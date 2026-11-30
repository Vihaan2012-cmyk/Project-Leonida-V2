//! Statements that need not be written: a `Let` nothing reads that has no effect, and an SCC write the block
//! writes again before reading it (`s_and_saveexec` and its kind set SCC from the whole new exec, which programs
//! seldom test, and the test cost a 64-bit compare and its inputs at every branch).

use shader_ir::{Expr, Function, ImageOp, Reg, Stmt, Terminator};

/// The temporaries `stmt` reads.
fn reads(stmt: &Stmt) -> Vec<u32> {
    match stmt {
        Stmt::Let(_, expr) => expr.operands(),
        Stmt::Set(_, t) | Stmt::SetPair(_, t) | Stmt::SetLane(_, t) | Stmt::Message(_, t) => {
            vec![*t]
        }
        Stmt::SetRelative(_, a, b) | Stmt::WriteLane(_, a, b) | Stmt::LdsStore(a, b) => {
            vec![*a, *b]
        }
        Stmt::Export { values, .. } => values.iter().flatten().copied().collect(),
        Stmt::Store {
            when,
            address,
            value,
        } => when.iter().copied().chain([*address, *value]).collect(),
        Stmt::TypedStore {
            format,
            address,
            in_range,
            values,
            ..
        } => [*format, *address, *in_range]
            .into_iter()
            .chain(values.iter().copied())
            .collect(),
        Stmt::ImageStore { image, values } => image
            .operands()
            .into_iter()
            .chain(values.iter().flatten().copied())
            .collect(),
        Stmt::FetchVertexInputs | Stmt::Barrier => Vec::new(),
    }
}

/// Per block and statement, whether the statement can be left out.
pub(super) fn dead(function: &Function) -> Vec<Vec<bool>> {
    let mut dead: Vec<Vec<bool>> = function
        .blocks
        .iter()
        .map(|block| {
            let mut out = vec![false; block.stmts.len()];
            let mut overwritten = false;
            for (at, stmt) in block.stmts.iter().enumerate().rev() {
                match stmt {
                    Stmt::Set(Reg::Scc, _) => {
                        out[at] = overwritten;
                        overwritten = true;
                    }
                    Stmt::Let(_, Expr::Get(Reg::Scc)) => overwritten = false,
                    _ => {}
                }
            }
            out
        })
        .collect();
    loop {
        let mut used = vec![false; function.temps as usize];
        for (block, flags) in function.blocks.iter().zip(&dead) {
            for (stmt, gone) in block.stmts.iter().zip(flags) {
                if !gone {
                    for t in reads(stmt) {
                        used[t as usize] = true;
                    }
                }
            }
            if let Terminator::Branch(t, ..) = block.terminator {
                used[t as usize] = true;
            }
        }
        let mut changed = false;
        for (block, flags) in function.blocks.iter().zip(dead.iter_mut()) {
            for (stmt, gone) in block.stmts.iter().zip(flags.iter_mut()) {
                if let Stmt::Let(t, expr) = stmt
                    && !*gone
                    && !used[*t as usize]
                    && !matches!(expr, Expr::Atomic { .. })
                    && !matches!(expr, Expr::Image(image) if matches!(image.op, ImageOp::Atomic(_)))
                {
                    *gone = true;
                    changed = true;
                }
            }
        }
        if !changed {
            return dead;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shader_ir::{Bin, Block};

    #[test]
    fn unread_values_and_overwritten_scc_writes_are_left_out() {
        let function = Function {
            wave64: false,
            blocks: vec![Block {
                pc: 0,
                stmts: vec![
                    Stmt::Let(0, Expr::Const(1)),
                    Stmt::Let(1, Expr::Const(2)),
                    Stmt::Let(2, Expr::Bin(Bin::Add, 0, 1)),
                    Stmt::Set(Reg::Scc, 2),
                    Stmt::Let(3, Expr::Const(0)),
                    Stmt::Set(Reg::Scc, 3),
                    Stmt::Let(4, Expr::Const(7)),
                    Stmt::Set(Reg::S(0), 1),
                ],
                terminator: Terminator::End,
            }],
            temps: 5,
            ordered: false,
            upper_lanes: false,
        };
        assert_eq!(
            dead(&function)[0],
            [true, false, true, true, false, false, true, false]
        );
    }
}
