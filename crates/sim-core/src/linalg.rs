//! Dense linear solver for the modified nodal analysis (MNA) system.
//!
//! The solver is deterministic: Gaussian elimination with partial pivoting in
//! fixed row/column order, using only IEEE-754 addition, subtraction,
//! multiplication, and division. No wall-clock, randomness, or platform math
//! functions are involved, so native and WASM builds produce identical bits.

/// Error returned by [`solve_dense`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinearError {
    /// Matrix is singular: elimination found no pivot above tolerance.
    Singular {
        /// Column where elimination stopped.
        column: usize,
    },
    /// The computed solution contains a non-finite value.
    NonFinite,
}

/// Absolute pivot floor. Conductances are at least `GMIN` (1e-12 S) for
/// connected nodes, so a genuinely singular system reaches exact zero or a
/// residual far below this bound.
const SINGULAR_PIVOT_TOLERANCE: f64 = 1e-18;

/// Solves `a * x = b` for `x` using Gaussian elimination with partial pivoting.
///
/// `a` is a row-major `n * n` matrix that is overwritten during elimination;
/// `b` is an `n`-element right-hand side that is overwritten as well.
pub(crate) fn solve_dense(n: usize, a: &mut [f64], b: &mut [f64]) -> Result<Vec<f64>, LinearError> {
    debug_assert_eq!(a.len(), n * n);
    debug_assert_eq!(b.len(), n);

    for column in 0..n {
        let mut pivot_row = column;
        let mut pivot_abs = a[column * n + column].abs();
        for row in (column + 1)..n {
            let candidate = a[row * n + column].abs();
            if candidate > pivot_abs {
                pivot_abs = candidate;
                pivot_row = row;
            }
        }
        if !pivot_abs.is_finite() || pivot_abs <= SINGULAR_PIVOT_TOLERANCE {
            return Err(LinearError::Singular { column });
        }
        if pivot_row != column {
            for k in 0..n {
                a.swap(column * n + k, pivot_row * n + k);
            }
            b.swap(column, pivot_row);
        }
        let pivot = a[column * n + column];
        for row in (column + 1)..n {
            let entry = a[row * n + column];
            if entry == 0.0 {
                continue;
            }
            let factor = entry / pivot;
            a[row * n + column] = 0.0;
            for k in (column + 1)..n {
                a[row * n + k] -= factor * a[column * n + k];
            }
            b[row] -= factor * b[column];
        }
    }

    let mut solution = vec![0.0; n];
    for row in (0..n).rev() {
        let mut sum = b[row];
        for k in (row + 1)..n {
            sum -= a[row * n + k] * solution[k];
        }
        solution[row] = sum / a[row * n + row];
    }
    if solution.iter().any(|value| !value.is_finite()) {
        return Err(LinearError::NonFinite);
    }
    Ok(solution)
}

#[cfg(test)]
mod tests {
    use super::{LinearError, solve_dense};

    #[test]
    fn solves_two_by_two_system() {
        // 2x + y = 5, x + 3y = 10 -> x = 1, y = 3.
        let mut a = [2.0, 1.0, 1.0, 3.0];
        let mut b = [5.0, 10.0];
        let x = solve_dense(2, &mut a, &mut b).unwrap();
        assert!((x[0] - 1.0).abs() < 1e-12);
        assert!((x[1] - 3.0).abs() < 1e-12);
    }

    #[test]
    fn reports_singular_matrix_with_column() {
        let mut a = [1.0, 1.0, 1.0, 1.0];
        let mut b = [1.0, 2.0];
        assert_eq!(
            solve_dense(2, &mut a, &mut b),
            Err(LinearError::Singular { column: 1 })
        );
    }

    #[test]
    fn reports_non_finite_solution() {
        let mut a = [1.0];
        let mut b = [f64::INFINITY];
        assert_eq!(solve_dense(1, &mut a, &mut b), Err(LinearError::NonFinite));
    }
}
