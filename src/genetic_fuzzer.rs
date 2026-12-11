use anyhow::{anyhow, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

const MAX_TEXT_LEN: usize = 4096;
const MAX_ARRAY_LEN: usize = 64;
const MAX_POPULATION: usize = 512;
const MAX_GENERATIONS: usize = 500;

/// Deterministic 64-bit SplitMix64 PRNG for reproducible GA fuzzing without external crates.
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            return 0;
        }
        (self.next_u64() % (bound as u64)) as usize
    }

    pub fn next_f64(&mut self) -> f64 {
        // Upper 53 bits mapped to [0.0, 1.0)
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }

    pub fn gen_bool(&mut self, probability: f64) -> bool {
        self.next_f64() < probability.clamp(0.0, 1.0)
    }
}

/// A single typed parameter gene in a fuzzing chromosome.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum Gene {
    Int(i64),
    Float(f64),
    Bool(bool),
    Text(String),
    Array(Vec<Gene>),
    Object(Vec<(String, Gene)>),
}

impl Gene {
    /// Convert gene to a JSON value for harness / CLI / env injection.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Gene::Int(v) => serde_json::json!(v),
            Gene::Float(v) => {
                if v.is_finite() {
                    serde_json::json!(v)
                } else if v.is_nan() {
                    serde_json::Value::String("NaN".to_string())
                } else if v.is_sign_positive() {
                    serde_json::Value::String("Infinity".to_string())
                } else {
                    serde_json::Value::String("-Infinity".to_string())
                }
            }
            Gene::Bool(b) => serde_json::json!(b),
            Gene::Text(s) => serde_json::json!(s),
            Gene::Array(items) => {
                serde_json::Value::Array(items.iter().map(Gene::to_json).collect())
            }
            Gene::Object(entries) => {
                let mut map = serde_json::Map::new();
                for (k, v) in entries {
                    map.insert(k.clone(), v.to_json());
                }
                serde_json::Value::Object(map)
            }
        }
    }

    /// Render gene as an idiomatic Rust literal expression for exported tests.
    pub fn to_rust_expr(&self) -> String {
        match self {
            Gene::Int(v) => format!("{}_i64", v),
            Gene::Float(v) => {
                if v.is_nan() {
                    "f64::NAN".to_string()
                } else if *v == f64::INFINITY {
                    "f64::INFINITY".to_string()
                } else if *v == f64::NEG_INFINITY {
                    "f64::NEG_INFINITY".to_string()
                } else {
                    format!("{:?}_f64", v)
                }
            }
            Gene::Bool(b) => b.to_string(),
            Gene::Text(s) => format!("{:?}", s),
            Gene::Array(items) => {
                let rendered: Vec<String> = items.iter().map(Gene::to_rust_expr).collect();
                format!("vec![{}]", rendered.join(", "))
            }
            Gene::Object(entries) => {
                let rendered: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| format!("({:?}, {})", k, v.to_rust_expr()))
                    .collect();
                format!("[{}]", rendered.join(", "))
            }
        }
    }

    /// Mutate this gene using boundary-focused and injection-focused strategies.
    pub fn mutate(&mut self, rng: &mut SplitMix64) {
        match self {
            Gene::Int(v) => {
                const INT_BOUNDARIES: &[i64] = &[
                    0,
                    1,
                    -1,
                    2,
                    -2,
                    127,
                    128,
                    255,
                    256,
                    i32::MIN as i64,
                    i32::MAX as i64,
                    i64::MIN,
                    i64::MIN + 1,
                    i64::MAX - 1,
                    i64::MAX,
                ];
                match rng.next_usize(4) {
                    0 => *v = INT_BOUNDARIES[rng.next_usize(INT_BOUNDARIES.len())],
                    1 => {
                        let bit = rng.next_usize(64);
                        *v ^= 1i64 << bit;
                    }
                    2 => {
                        let delta = (rng.next_usize(65) as i64) - 32;
                        *v = v.saturating_add(delta);
                    }
                    _ => *v = v.wrapping_neg(),
                }
            }
            Gene::Float(v) => {
                const FLOAT_BOUNDARIES: &[f64] = &[
                    0.0,
                    -0.0,
                    1.0,
                    -1.0,
                    f64::EPSILON,
                    -f64::EPSILON,
                    f64::NAN,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    f64::MIN,
                    f64::MAX,
                ];
                match rng.next_usize(3) {
                    0 => *v = FLOAT_BOUNDARIES[rng.next_usize(FLOAT_BOUNDARIES.len())],
                    1 => {
                        if v.is_finite() {
                            let delta = (rng.next_f64() - 0.5) * 100.0;
                            *v += delta;
                        } else {
                            *v = (rng.next_f64() - 0.5) * 10.0;
                        }
                    }
                    _ => {
                        if v.is_finite() {
                            *v *= -2.0;
                        } else {
                            *v = 0.0;
                        }
                    }
                }
            }
            Gene::Bool(b) => {
                *b = !*b;
            }
            Gene::Text(s) => {
                const INJECTIONS: &[&str] = &[
                    "",
                    "\0",
                    "null\0byte",
                    "' OR '1'='1",
                    "\"; rm -rf / #",
                    "../../etc/passwd",
                    "a|b;c&&d",
                    "\r\n\r\n",
                    "{{7*7}}",
                    "${IFS}",
                    "🦀🔥\u{FFFD}",
                    "   ",
                ];
                match rng.next_usize(5) {
                    0 => *s = INJECTIONS[rng.next_usize(INJECTIONS.len())].to_string(),
                    1 => {
                        let snippet = INJECTIONS[rng.next_usize(INJECTIONS.len())];
                        if s.len() + snippet.len() <= MAX_TEXT_LEN {
                            s.push_str(snippet);
                        }
                    }
                    2 => {
                        if !s.is_empty() {
                            let chars: Vec<char> = s.chars().collect();
                            let idx = rng.next_usize(chars.len());
                            let mut next = String::with_capacity(s.len());
                            for (i, ch) in chars.into_iter().enumerate() {
                                if i != idx {
                                    next.push(ch);
                                }
                            }
                            *s = next;
                        } else {
                            *s = "fuzz".to_string();
                        }
                    }
                    3 => {
                        if s.len() * 2 <= MAX_TEXT_LEN && !s.is_empty() {
                            let copy = s.clone();
                            s.push_str(&copy);
                        } else {
                            *s = crate::security::truncate_utf8(s, MAX_TEXT_LEN / 2).to_string();
                        }
                    }
                    _ => {
                        let byte_val = (rng.next_usize(95) + 32) as u8;
                        if s.len() < MAX_TEXT_LEN {
                            s.push(byte_val as char);
                        }
                    }
                }
            }
            Gene::Array(items) => match rng.next_usize(4) {
                0 => {
                    if !items.is_empty() {
                        let idx = rng.next_usize(items.len());
                        items[idx].mutate(rng);
                    } else {
                        items.push(Gene::Int(0));
                    }
                }
                1 => {
                    if items.len() < MAX_ARRAY_LEN {
                        let next_item = if let Some(first) = items.first() {
                            let mut cloned = first.clone();
                            cloned.mutate(rng);
                            cloned
                        } else {
                            Gene::Int(rng.next_usize(256) as i64)
                        };
                        items.push(next_item);
                    }
                }
                2 => {
                    if !items.is_empty() {
                        let idx = rng.next_usize(items.len());
                        items.remove(idx);
                    }
                }
                _ => {
                    if items.len() >= 2 {
                        let a = rng.next_usize(items.len());
                        let b = rng.next_usize(items.len());
                        items.swap(a, b);
                    } else {
                        items.clear();
                    }
                }
            },
            Gene::Object(entries) => {
                if entries.is_empty() {
                    entries.push(("key".to_string(), Gene::Text("val".to_string())));
                    return;
                }
                match rng.next_usize(3) {
                    0 => {
                        let idx = rng.next_usize(entries.len());
                        entries[idx].1.mutate(rng);
                    }
                    1 => {
                        if entries.len() < MAX_ARRAY_LEN {
                            let idx = rng.next_usize(entries.len());
                            let mut cloned_val = entries[idx].1.clone();
                            cloned_val.mutate(rng);
                            entries.push((format!("extra_{}", entries.len()), cloned_val));
                        }
                    }
                    _ => {
                        if entries.len() > 1 {
                            let idx = rng.next_usize(entries.len());
                            entries.remove(idx);
                        }
                    }
                }
            }
        }
    }
}

/// A chromosome represents one complete multi-parameter test input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Chromosome {
    pub genes: Vec<Gene>,
}

impl Chromosome {
    pub fn new(genes: Vec<Gene>) -> Self {
        Self { genes }
    }

    pub fn to_json_args(&self) -> serde_json::Value {
        serde_json::Value::Array(self.genes.iter().map(Gene::to_json).collect())
    }

    pub fn to_rust_args_expr(&self) -> String {
        self.genes
            .iter()
            .map(Gene::to_rust_expr)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Execution & coverage result for a single chromosome evaluation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationResult {
    pub covered_branches: BTreeSet<String>,
    pub runtime_us: u64,
    pub crashed_or_failed: bool,
    pub diagnostic: Option<String>,
}

/// Pluggable fitness evaluator interface.
pub trait FitnessEvaluator {
    fn evaluate(&self, chromosome: &Chromosome) -> Result<EvaluationResult>;
}

/// Command/coverage-backed evaluator that invokes a target command or `cargo test`
/// with `ORBIT_FUZZ_INPUT` JSON and tracks coverage/behavior.
#[derive(Debug, Clone)]
pub struct CommandFitnessEvaluator {
    pub target_command: String,
    pub workspace: std::path::PathBuf,
}

impl CommandFitnessEvaluator {
    pub fn new(target_command: impl Into<String>, workspace: impl AsRef<Path>) -> Self {
        Self {
            target_command: target_command.into(),
            workspace: workspace.as_ref().to_path_buf(),
        }
    }
}

impl FitnessEvaluator for CommandFitnessEvaluator {
    fn evaluate(&self, chromosome: &Chromosome) -> Result<EvaluationResult> {
        let payload = serde_json::to_string(&chromosome.to_json_args())?;
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(&self.target_command)
            .env("ORBIT_FUZZ_INPUT", &payload)
            .current_dir(&self.workspace)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }
        crate::security::scrub_sensitive_env(&mut cmd);
        let mut child = cmd.spawn()?;
        // Drain stdout/stderr concurrently on bounded reader threads to prevent 64 KiB pipe-buffer deadlocks
        const MAX_CHILD_OUTPUT_BYTES: u64 = 1024 * 1024;
        let stdout_handle = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = pipe
                    .by_ref()
                    .take(MAX_CHILD_OUTPUT_BYTES)
                    .read_to_end(&mut buf);
                buf
            })
        });
        let stderr_handle = child.stderr.take().map(|mut pipe| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = Vec::new();
                let _ = pipe
                    .by_ref()
                    .take(MAX_CHILD_OUTPUT_BYTES)
                    .read_to_end(&mut buf);
                buf
            })
        });

        let timeout = std::time::Duration::from_secs(15);
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if start.elapsed() >= timeout {
                #[cfg(unix)]
                {
                    let pgid = child.id();
                    let _ = Command::new("kill")
                        .args(["-KILL", &format!("-{}", pgid)])
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status();
                }
                let _ = child.kill();
                let _ = child.wait();
                // Detach reader threads on timeout so an unkilled grandchild cannot block return
                drop(stdout_handle);
                drop(stderr_handle);
                return Ok(EvaluationResult {
                    covered_branches: BTreeSet::from(["timeout".to_string()]),
                    runtime_us: start.elapsed().as_micros().max(1) as u64,
                    crashed_or_failed: true,
                    diagnostic: Some("Evaluation timed out after 15s".to_string()),
                });
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        let stdout_bytes = stdout_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let stderr_bytes = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let output = std::process::Output {
            status,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        };
        let runtime_us = start.elapsed().as_micros().max(1) as u64;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut branches = BTreeSet::new();

        // Parse explicit `BRANCH:<id>` markers if emitted by instrumented harness
        for line in stdout.lines().chain(stderr.lines()) {
            if let Some(id) = line.strip_prefix("BRANCH:") {
                let trimmed = id.trim();
                if !trimmed.is_empty() {
                    branches.insert(trimmed.to_string());
                }
            }
        }

        // Fallback behavioral fingerprint when no explicit branch markers are emitted
        if branches.is_empty() {
            let code = output.status.code().unwrap_or(-1);
            branches.insert(format!("exit:{}", code));
            if let Some(first_err) = stderr.lines().find(|l| !l.trim().is_empty()) {
                branches.insert(format!(
                    "err:{}",
                    first_err.chars().take(64).collect::<String>()
                ));
            }
        }

        let crashed_or_failed = !output.status.success();
        let diagnostic = if crashed_or_failed {
            Some(stderr.trim().chars().take(240).collect())
        } else {
            None
        };

        Ok(EvaluationResult {
            covered_branches: branches,
            runtime_us,
            crashed_or_failed,
            diagnostic,
        })
    }
}

/// Configuration for the Genetic Algorithm fuzzer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneticConfig {
    pub population_size: usize,
    pub generations: usize,
    pub tournament_size: usize,
    pub crossover_rate: f64,
    pub mutation_rate: f64,
    pub elitism_count: usize,
    pub seed: u64,
}

impl Default for GeneticConfig {
    fn default() -> Self {
        Self {
            population_size: 24,
            generations: 20,
            tournament_size: 3,
            crossover_rate: 0.75,
            mutation_rate: 0.40,
            elitism_count: 2,
            seed: 0x5EED_0EB1_7000_0001,
        }
    }
}

impl GeneticConfig {
    pub fn sanitized(mut self) -> Self {
        self.population_size = self.population_size.clamp(2, MAX_POPULATION);
        self.generations = self.generations.clamp(1, MAX_GENERATIONS);
        self.tournament_size = self.tournament_size.clamp(1, self.population_size);
        self.crossover_rate = self.crossover_rate.clamp(0.0, 1.0);
        self.mutation_rate = self.mutation_rate.clamp(0.0, 1.0);
        self.elitism_count = self.elitism_count.min(self.population_size);
        self
    }
}

/// Recorded test case with its discovered branches and runtime cost.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestCaseRecord {
    pub id: usize,
    pub chromosome: Chromosome,
    pub covered_branches: BTreeSet<String>,
    pub runtime_us: u64,
    pub fitness: f64,
    pub crashed_or_failed: bool,
    pub diagnostic: Option<String>,
}

/// Result of a full GA evolution run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionReport {
    pub target: String,
    pub generations_run: usize,
    pub total_evaluations: usize,
    pub unique_branches_covered: usize,
    pub crash_inputs: Vec<TestCaseRecord>,
    pub corpus: Vec<TestCaseRecord>,
    pub minimized: MinimizedSuite,
}

impl EvolutionReport {
    pub fn format_summary(&self) -> String {
        format!(
            "=== GENETIC FUZZER REPORT ===\n\
             Target: {}\n\
             Generations: {}\n\
             Evaluations: {}\n\
             Unique branches: {}\n\
             Crash/failure inputs: {}\n\
             Corpus -> Minimized: {} -> {} tests ({:.1}% reduction)",
            self.target,
            self.generations_run,
            self.total_evaluations,
            self.unique_branches_covered,
            self.crash_inputs.len(),
            self.minimized.original_count,
            self.minimized.minimized_count,
            self.minimized.reduction_pct
        )
    }
}

/// Result of greedy Set Cover test suite minimization.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MinimizedSuite {
    pub original_count: usize,
    pub minimized_count: usize,
    pub covered_branch_count: usize,
    pub reduction_pct: f64,
    pub selected: Vec<TestCaseRecord>,
}

impl MinimizedSuite {
    /// Export the minimized test cases as idiomatic Rust `#[test]` functions.
    pub fn export_rust_tests(&self, fn_name: &str) -> String {
        let safe_fn = fn_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();

        let mut out =
            String::from("// Auto-generated minimal covering test suite by Orbit GA Fuzzer\n");
        for (idx, tc) in self.selected.iter().enumerate() {
            let args = tc.chromosome.to_rust_args_expr();
            let branches: Vec<&str> = tc.covered_branches.iter().map(String::as_str).collect();
            out.push_str(&format!(
                "#[test]\nfn fuzz_{}_{}() {{\n    // Covers {} branches: {}\n    let _ = {}({});\n}}\n\n",
                safe_fn,
                idx,
                branches.len(),
                branches.join(", "),
                safe_fn,
                args
            ));
        }
        out
    }
}

/// Core Evolutionary & Genetic Algorithm Coverage-Guided Test Engine.
pub struct GeneticTestEngine {
    pub config: GeneticConfig,
    rng: SplitMix64,
}

impl GeneticTestEngine {
    pub fn new(config: GeneticConfig) -> Self {
        let config = config.sanitized();
        let rng = SplitMix64::new(config.seed);
        Self { config, rng }
    }

    /// Tournament selection over evaluated population.
    pub fn tournament_select<'a>(
        &mut self,
        population: &'a [TestCaseRecord],
    ) -> &'a TestCaseRecord {
        let mut best_idx = self.rng.next_usize(population.len());
        for _ in 1..self.config.tournament_size {
            let candidate_idx = self.rng.next_usize(population.len());
            if population[candidate_idx].fitness > population[best_idx].fitness {
                best_idx = candidate_idx;
            }
        }
        &population[best_idx]
    }

    /// Two-point crossover over chromosome gene slices.
    pub fn two_point_crossover(
        &mut self,
        parent_a: &Chromosome,
        parent_b: &Chromosome,
    ) -> (Chromosome, Chromosome) {
        let len = parent_a.genes.len().min(parent_b.genes.len());
        if len <= 1 || !self.rng.gen_bool(self.config.crossover_rate) {
            return (parent_a.clone(), parent_b.clone());
        }

        let mut p1 = self.rng.next_usize(len);
        let mut p2 = self.rng.next_usize(len);
        if p1 > p2 {
            std::mem::swap(&mut p1, &mut p2);
        }

        let mut child_a = parent_a.genes.clone();
        let mut child_b = parent_b.genes.clone();
        for i in p1..=p2 {
            child_a[i] = parent_b.genes[i].clone();
            child_b[i] = parent_a.genes[i].clone();
        }

        (Chromosome::new(child_a), Chromosome::new(child_b))
    }

    /// Mutate a chromosome according to `mutation_rate`.
    pub fn mutate_chromosome(&mut self, chromosome: &mut Chromosome) {
        if chromosome.genes.is_empty() {
            return;
        }
        let mut mutated = false;
        for gene in &mut chromosome.genes {
            if self.rng.gen_bool(self.config.mutation_rate) {
                gene.mutate(&mut self.rng);
                mutated = true;
            }
        }
        // Guarantee at least one gene mutates when called on non-empty chromosome if rate > 0
        if !mutated && self.config.mutation_rate > 0.0 {
            let idx = self.rng.next_usize(chromosome.genes.len());
            chromosome.genes[idx].mutate(&mut self.rng);
        }
    }

    /// Compute branch-per-microsecond fitness with novelty and crash bonuses.
    pub fn compute_fitness(
        eval: &EvaluationResult,
        global_seen: &BTreeSet<String>,
    ) -> (f64, usize) {
        let novel = eval
            .covered_branches
            .iter()
            .filter(|b| !global_seen.contains(*b))
            .count();
        let total = eval.covered_branches.len();
        let crash_bonus = if eval.crashed_or_failed { 1000.0 } else { 0.0 };
        let runtime_ms = (eval.runtime_us.max(1) as f64 / 1000.0).max(0.001);
        let score = ((novel as f64) * 100.0 + (total as f64) + crash_bonus) / runtime_ms;
        (score, novel)
    }

    /// Run the evolutionary fuzzing loop against `evaluator` starting from `seeds`.
    pub fn evolve<E: FitnessEvaluator>(
        &mut self,
        target: &str,
        seeds: Vec<Chromosome>,
        evaluator: &E,
    ) -> Result<EvolutionReport> {
        if seeds.is_empty() {
            return Err(anyhow!("At least one seed chromosome is required"));
        }

        let mut population_chroms = Vec::with_capacity(self.config.population_size);
        for i in 0..self.config.population_size {
            let mut c = seeds[i % seeds.len()].clone();
            if i >= seeds.len() {
                self.mutate_chromosome(&mut c);
            }
            population_chroms.push(c);
        }

        let mut global_seen = BTreeSet::new();
        let mut corpus: Vec<TestCaseRecord> = Vec::new();
        let mut crash_inputs: Vec<TestCaseRecord> = Vec::new();
        let mut next_id = 0usize;
        let mut total_evaluations = 0usize;

        for _gen in 0..self.config.generations {
            let mut evaluated = Vec::with_capacity(population_chroms.len());

            for chrom in &population_chroms {
                let eval = evaluator.evaluate(chrom)?;
                total_evaluations += 1;
                let (fitness, novel) = Self::compute_fitness(&eval, &global_seen);

                let record = TestCaseRecord {
                    id: next_id,
                    chromosome: chrom.clone(),
                    covered_branches: eval.covered_branches.clone(),
                    runtime_us: eval.runtime_us,
                    fitness,
                    crashed_or_failed: eval.crashed_or_failed,
                    diagnostic: eval.diagnostic.clone(),
                };
                next_id += 1;

                const MAX_CORPUS: usize = 4096;
                if novel > 0 || eval.crashed_or_failed {
                    for b in &eval.covered_branches {
                        global_seen.insert(b.clone());
                    }
                    if eval.crashed_or_failed && crash_inputs.len() < MAX_CORPUS {
                        crash_inputs.push(record.clone());
                    }
                    if corpus.len() < MAX_CORPUS {
                        corpus.push(record.clone());
                    }
                } else if corpus.is_empty() {
                    corpus.push(record.clone());
                }

                evaluated.push(record);
            }

            evaluated.sort_by(|a, b| {
                b.fitness
                    .partial_cmp(&a.fitness)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            // Build next generation with elitism + tournament selection + crossover + mutation
            let mut next_pop = Vec::with_capacity(self.config.population_size);
            for elite in evaluated.iter().take(self.config.elitism_count) {
                next_pop.push(elite.chromosome.clone());
            }

            while next_pop.len() < self.config.population_size {
                let p1 = self.tournament_select(&evaluated).chromosome.clone();
                let p2 = self.tournament_select(&evaluated).chromosome.clone();
                let (mut c1, mut c2) = self.two_point_crossover(&p1, &p2);
                self.mutate_chromosome(&mut c1);
                next_pop.push(c1);
                if next_pop.len() < self.config.population_size {
                    self.mutate_chromosome(&mut c2);
                    next_pop.push(c2);
                }
            }

            population_chroms = next_pop;
        }

        let minimized = Self::minimize_suite(&corpus);
        Ok(EvolutionReport {
            target: target.to_string(),
            generations_run: self.config.generations,
            total_evaluations,
            unique_branches_covered: global_seen.len(),
            crash_inputs,
            corpus,
            minimized,
        })
    }

    /// Solve greedy Set Cover to isolate the minimal subset of tests covering 100% of branches.
    pub fn minimize_suite(corpus: &[TestCaseRecord]) -> MinimizedSuite {
        let all_branches: BTreeSet<String> = corpus
            .iter()
            .flat_map(|tc| tc.covered_branches.iter().cloned())
            .collect();

        let mut uncovered = all_branches.clone();
        let mut used = vec![false; corpus.len()];
        let mut selected = Vec::new();

        while !uncovered.is_empty() {
            let mut best_idx: Option<usize> = None;
            let mut best_gain = 0usize;
            let mut best_runtime = u64::MAX;

            for (idx, tc) in corpus.iter().enumerate() {
                if used[idx] {
                    continue;
                }
                let gain = tc
                    .covered_branches
                    .iter()
                    .filter(|b| uncovered.contains(*b))
                    .count();
                if gain > best_gain
                    || (gain == best_gain && gain > 0 && tc.runtime_us < best_runtime)
                {
                    best_gain = gain;
                    best_runtime = tc.runtime_us;
                    best_idx = Some(idx);
                }
            }

            match best_idx {
                Some(idx) if best_gain > 0 => {
                    used[idx] = true;
                    for b in &corpus[idx].covered_branches {
                        uncovered.remove(b);
                    }
                    selected.push(corpus[idx].clone());
                }
                _ => break,
            }
        }

        let original_count = corpus.len();
        let minimized_count = selected.len();
        let reduction_pct = if original_count == 0 {
            0.0
        } else {
            ((original_count - minimized_count) as f64 / original_count as f64) * 100.0
        };

        MinimizedSuite {
            original_count,
            minimized_count,
            covered_branch_count: all_branches.len(),
            reduction_pct,
            selected,
        }
    }
}

/// Infer initial seed chromosomes from a Rust `file:function` target signature if present,
/// or fall back to a general multi-type seed chromosome.
pub fn infer_seeds_from_target(workspace: &Path, target: &str) -> Vec<Chromosome> {
    let default_seed = vec![
        Chromosome::new(vec![
            Gene::Int(0),
            Gene::Float(0.0),
            Gene::Text("seed".to_string()),
            Gene::Bool(false),
        ]),
        Chromosome::new(vec![
            Gene::Int(-1),
            Gene::Float(1.0),
            Gene::Text("".to_string()),
            Gene::Bool(true),
        ]),
    ];

    let Some((file_part, fn_part)) = target.split_once(':') else {
        return default_seed;
    };
    let Ok(full_path) = crate::security::WorkspaceSandbox::sanitize_path_with_mode(
        Path::new(file_part),
        workspace,
        crate::security::SandboxMode::Strict,
        false,
    ) else {
        return default_seed;
    };
    let Ok(content) = std::fs::read_to_string(full_path) else {
        return default_seed;
    };

    let pattern = format!(r"fn\s+{}\s*\(([^)]*)\)", regex::escape(fn_part));
    let Ok(re) = Regex::new(&pattern) else {
        return default_seed;
    };
    let Some(caps) = re.captures(&content) else {
        return default_seed;
    };

    let params_str = caps.get(1).map(|m| m.as_str()).unwrap_or("");
    let mut genes = Vec::new();
    for param in params_str.split(',') {
        let p = param.trim();
        if p.is_empty() || p.contains("self") {
            continue;
        }
        let ty = p.split(':').nth(1).unwrap_or("").trim();
        if ty.contains("bool") {
            genes.push(Gene::Bool(false));
        } else if ty.contains("f32") || ty.contains("f64") {
            genes.push(Gene::Float(0.0));
        } else if ty.contains("str") || ty.contains("String") {
            genes.push(Gene::Text(String::new()));
        } else if ty.contains("Vec") || ty.contains('[') {
            genes.push(Gene::Array(vec![Gene::Int(0)]));
        } else {
            genes.push(Gene::Int(0));
        }
    }

    if genes.is_empty() {
        default_seed
    } else {
        vec![Chromosome::new(genes)]
    }
}

/// Shared entry point for CLI `/evolve` and autonomous `tool:genetic_fuzz`.
pub fn run_evolve_session(
    workspace: &Path,
    target: &str,
    command: Option<&str>,
    config: GeneticConfig,
) -> Result<EvolutionReport> {
    let fn_filter = target.split(':').next_back().unwrap_or(target);
    if fn_filter.starts_with('-') {
        return Err(anyhow!("Invalid fuzz target filter '{}'", fn_filter));
    }
    let seeds = infer_seeds_from_target(workspace, target);
    let cmd = command
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or_else(|| format!("cargo test --quiet -- {}", fn_filter));
    let evaluator = CommandFitnessEvaluator::new(cmd, workspace);
    let mut engine = GeneticTestEngine::new(config);
    engine.evolve(target, seeds, &evaluator)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    /// Deterministic mock evaluator simulating nested multi-parameter branches.
    struct MockBranchEvaluator {
        calls: RefCell<usize>,
    }

    impl MockBranchEvaluator {
        fn new() -> Self {
            Self {
                calls: RefCell::new(0),
            }
        }
    }

    impl FitnessEvaluator for MockBranchEvaluator {
        fn evaluate(&self, chromosome: &Chromosome) -> Result<EvaluationResult> {
            *self.calls.borrow_mut() += 1;
            let mut branches = BTreeSet::new();
            branches.insert("entry".to_string());

            let mut crashed = false;
            if let Some(Gene::Int(x)) = chromosome.genes.first() {
                if *x < 0 {
                    branches.insert("neg_x".to_string());
                } else if *x == 0 {
                    branches.insert("zero_x".to_string());
                } else {
                    branches.insert("pos_x".to_string());
                }
                if *x == i64::MAX || *x == i64::MIN {
                    branches.insert("extreme_int".to_string());
                }
            }

            if let Some(Gene::Float(f)) = chromosome.genes.get(1) {
                if f.is_nan() {
                    branches.insert("nan_f".to_string());
                } else if f.is_infinite() {
                    branches.insert("inf_f".to_string());
                }
            }

            if let Some(Gene::Text(s)) = chromosome.genes.get(2) {
                if s.contains('\0') {
                    branches.insert("null_byte_str".to_string());
                    crashed = true;
                }
                if s.contains("../") {
                    branches.insert("traversal_str".to_string());
                }
            }

            Ok(EvaluationResult {
                covered_branches: branches,
                runtime_us: 100,
                crashed_or_failed: crashed,
                diagnostic: if crashed {
                    Some("panic on null byte".to_string())
                } else {
                    None
                },
            })
        }
    }

    #[test]
    fn test_prng_determinism_and_zero_bound() {
        let mut r1 = SplitMix64::new(42);
        let mut r2 = SplitMix64::new(42);
        for _ in 0..10 {
            assert_eq!(r1.next_u64(), r2.next_u64());
        }
        assert_eq!(r1.next_usize(0), 0);
    }

    #[test]
    fn test_two_point_crossover_swaps_middle_segment() {
        let mut engine = GeneticTestEngine::new(GeneticConfig {
            crossover_rate: 1.0,
            seed: 7,
            ..Default::default()
        });
        let a = Chromosome::new(vec![Gene::Int(1), Gene::Int(2), Gene::Int(3), Gene::Int(4)]);
        let b = Chromosome::new(vec![
            Gene::Int(10),
            Gene::Int(20),
            Gene::Int(30),
            Gene::Int(40),
        ]);
        let (c1, c2) = engine.two_point_crossover(&a, &b);
        assert_eq!(c1.genes.len(), 4);
        assert_eq!(c2.genes.len(), 4);
        // Combined multiset of each gene position is preserved
        for i in 0..4 {
            let pair = (c1.genes[i].clone(), c2.genes[i].clone());
            assert!(
                pair == (a.genes[i].clone(), b.genes[i].clone())
                    || pair == (b.genes[i].clone(), a.genes[i].clone())
            );
        }
    }

    #[test]
    fn test_ga_discovers_branches_and_minimizes_suite() {
        let mut engine = GeneticTestEngine::new(GeneticConfig {
            population_size: 20,
            generations: 25,
            seed: 12345,
            ..Default::default()
        });
        let seeds = vec![Chromosome::new(vec![
            Gene::Int(5),
            Gene::Float(1.0),
            Gene::Text("hello".to_string()),
        ])];
        let eval = MockBranchEvaluator::new();
        let report = engine.evolve("mock::fn", seeds, &eval).unwrap();

        assert_eq!(report.generations_run, 25);
        assert_eq!(report.total_evaluations, 20 * 25);
        assert!(report.unique_branches_covered >= 4);
        assert!(report.minimized.minimized_count <= report.minimized.original_count);
        assert!(report.minimized.minimized_count >= 1);

        let rust_tests = report.minimized.export_rust_tests("parse_frame");
        assert!(rust_tests.contains("#[test]"));
        assert!(rust_tests.contains("fn fuzz_parse_frame_0()"));
    }

    #[test]
    fn test_set_cover_minimization_eliminates_redundant_tests() {
        let make_tc = |id: usize, branches: &[&str], runtime_us: u64| TestCaseRecord {
            id,
            chromosome: Chromosome::new(vec![Gene::Int(id as i64)]),
            covered_branches: branches.iter().map(|s| (*s).to_string()).collect(),
            runtime_us,
            fitness: 1.0,
            crashed_or_failed: false,
            diagnostic: None,
        };

        let corpus = vec![
            make_tc(0, &["b1", "b2"], 50),
            make_tc(1, &["b1"], 10),              // redundant with 0
            make_tc(2, &["b2", "b3"], 40),        // needed for b3
            make_tc(3, &["b1", "b2", "b3"], 200), // covers all in 1 test!
        ];

        let min = GeneticTestEngine::minimize_suite(&corpus);
        assert_eq!(min.original_count, 4);
        assert_eq!(min.minimized_count, 1);
        assert_eq!(min.selected[0].id, 3);
        assert_eq!(min.covered_branch_count, 3);
        assert!((min.reduction_pct - 75.0).abs() < 1e-6);
    }

    #[test]
    fn test_infer_seeds_from_rust_signature() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("proto.rs");
        std::fs::write(
            &src,
            "pub fn parse_frame(len: usize, ratio: f64, raw: &str, ok: bool) {}\n",
        )
        .unwrap();

        let seeds = infer_seeds_from_target(dir.path(), "proto.rs:parse_frame");
        assert_eq!(seeds.len(), 1);
        assert_eq!(
            seeds[0].genes,
            vec![
                Gene::Int(0),
                Gene::Float(0.0),
                Gene::Text(String::new()),
                Gene::Bool(false),
            ]
        );
    }

    #[test]
    fn test_gene_text_multibyte_halving_never_panics() {
        let mut rng = SplitMix64::new(42);
        let mut gene = Gene::Text(format!("a{}", "🦀".repeat(600)));
        for _ in 0..200 {
            gene.mutate(&mut rng);
            if let Gene::Text(ref s) = gene {
                assert!(s.len() <= MAX_TEXT_LEN);
            }
        }
    }
}
