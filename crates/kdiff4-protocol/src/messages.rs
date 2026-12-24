use std::ops::Range;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::engine::{CharRun, Comparison, ComparisonOptions, EngineCapabilities, Region};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Document {
    A,
    B,
    C,
    D,
}

impl Document {
    pub const ALL: [Document; 4] = [Document::A, Document::B, Document::C, Document::D];

    pub fn letter(&self) -> &'static str {
        match self {
            Document::A => "A",
            Document::B => "B",
            Document::C => "C",
            Document::D => "D",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Revision(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    pub id: RequestId,
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Command {
    Open(OpenFiles),
    /// Reloads A, B or C from a (possibly new) path and recomputes the comparison. D is rebuilt from the new regions and its undo history starts over; the host answers with a new snapshot.
    LoadSource {
        document: Document,
        path: PathBuf,
    },
    /// Reads every source document again from its path and recomputes the comparison, like `LoadSource` for all of them at once: the alignment marks and applied alignments are dropped, D is rebuilt and its undo history starts over; the host answers with a new snapshot. Fails with `ErrorKind::NeedsConfirmation` when D holds choices or edits and `confirmed` is not set. On failure the session is unchanged.
    Reload {
        confirmed: bool,
    },
    EditOutput(OutputEdit),
    /// Makes several replacements in D's text as one undo step; each changes the regions like an `EditOutput` of its own. `base` is the revision the ranges refer to; the ranges are in order and apart. Does nothing without replacements. On failure D is unchanged.
    ReplaceInOutput {
        base: Revision,
        replacements: Vec<OutputReplacement>,
    },
    /// Sets the choice of region `region`, dropping its hand edits. `base` is the revision the region index refers to.
    SetChoice {
        base: Revision,
        region: usize,
        choice: Choice,
    },
    /// Chooses the hunk of `document` for every unresolved region. One undo step; does nothing when no region is unresolved.
    ChooseForUnresolved {
        base: Revision,
        document: Document,
    },
    /// Replaces D with one source in a single undo step. Hand edits require confirmation for `base`.
    ChooseEverywhere {
        base: Revision,
        document: Document,
        confirmed: bool,
    },
    /// Changes where D is saved, without writing it. `None` makes D an unnamed in-memory document.
    SetOutputPath(Option<PathBuf>),
    Save,
    SaveAs(PathBuf),
    /// Chooses the line ending style D is saved with, replacing what the sources gave. Stays until a source is loaded again or the session is reopened.
    SetOutputEol(EolStyle),
    /// Undoes the last undo step of D. Does nothing when there is none.
    Undo,
    /// Redoes the last undone step of D. Does nothing when there is none.
    Redo,
    /// Asks the host for a fresh snapshot.
    Resync,
    /// Recomputes the comparison with these options. Like a reload, D is rebuilt from the new regions and its undo history starts over; the host answers with a new snapshot. On failure the session is unchanged.
    SetComparisonOptions(ComparisonOptions),
    /// Moves the current region from region `from` (the current region when `None`) to the next or previous difference or conflict. Nothing changes when there is none. `base` is the revision `from` refers to. With `include_alignments`, a difference move also stops at the first region of every applied alignment, whether or not its hunks differ.
    Navigate {
        base: Revision,
        from: Option<usize>,
        to: Navigation,
        #[serde(default)]
        include_alignments: bool,
    },
    /// Makes region `region` current, or no region. `base` is the revision the index refers to.
    SetCurrentRegion {
        base: Revision,
        region: Option<usize>,
    },
    /// Marks the lines `lines` of a source document for alignment, under the lowest number that document has not used yet. An empty range is an anchor: the position before that line, which may be the document's line count. Nothing is compared again until `ApplyAlignments`. Rejected when it overlaps another mark of that document, or is an anchor strictly inside one.
    MarkAlignment {
        document: Document,
        lines: Range<usize>,
    },
    /// Marks the innermost function or method of a source document of `language` (a name the language selector shows) that holds `line` (its leading comments, header, body or closing line), like `MarkAlignment` with its lines. Rejected for a language the extractor can't parse and for a line no function holds.
    MarkFunctionAlignment {
        document: Document,
        line: usize,
        language: String,
    },
    /// Removes the mark `number` of a source document.
    RemoveAlignmentMark {
        document: Document,
        number: u32,
    },
    /// Moves the mark `number` of a source document to `lines`: stretches a range or shrinks it, or moves an anchor (an empty range) to another position. A range stays a range and an anchor stays an anchor. The mark becomes the user's own if Heuristics Alignment made it. Nothing is compared again until `ApplyAlignments`. Rejected when `lines` do not fit the document or cross another mark of that document.
    SetAlignmentMarkLines {
        document: Document,
        number: u32,
        lines: Range<usize>,
    },
    /// Gives the mark `number` of a source document the number `to`. When that document already has a mark `to`, the two swap numbers.
    RenumberAlignmentMark {
        document: Document,
        number: u32,
        to: u32,
    },
    /// Shows the complete alignment `number` at `slot` of the display order of the other alignments, counting from 0 at the top. Where the documents disagree on the order, the documents that don't agree with that place exchange the hunk of the alignment with the one that has its place there. Nothing is compared again until `ApplyAlignments`. Rejected when `number` is not a complete alignment, when `slot` is past the last alignment, or when no document keeps its order at that slot.
    PlaceAlignment {
        number: u32,
        slot: usize,
    },
    /// Removes every mark. The comparison keeps the alignments it was computed with until `ApplyAlignments`.
    ClearAlignmentMarks,
    /// Compares again with the alignments the marks give: every number marked in all source documents. Like a reload, D is rebuilt from the new regions, its choices, edits and undo history are dropped, and the host answers with a new snapshot. Does nothing when the marks give the alignments already applied. Fails with `ErrorKind::NeedsConfirmation` when D holds choices or edits and `confirmed` is not set.
    ApplyAlignments {
        confirmed: bool,
    },
    /// Finds the functions, methods, types and (when the options ask for them, and always with `within`) blocks of the source documents of `language` (a name the language selector shows) and pairs them across the documents; the entities inside a paired entity are paired in turn. With `within`, the number of an applied alignment, only what lies inside that alignment is paired. When `options.use_ai` is true, unmatched entities are additionally paired using the local AI `model`. The host answers with `Event::HeuristicProposal` and changes nothing. Rejected for a language the extractor can't parse, and for a `within` that is not an applied alignment.
    ProposeHeuristicAlignments {
        language: String,
        options: HeuristicOptions,
        #[serde(default)]
        within: Option<u32>,
        #[serde(default)]
        model: AiModel,
    },
    /// Replaces the marks of the previous heuristic alignments with `alignments`, one part per source document each (an empty range is an anchor), and applies all marks like `ApplyAlignments`. An alignment that collides with a mark the user made is left out. With `within`, only the heuristic marks nested inside that alignment are replaced and the others stay. On failure the marks are unchanged.
    ApplyHeuristicAlignments {
        alignments: Vec<Vec<Range<usize>>>,
        confirmed: bool,
        #[serde(default)]
        within: Option<u32>,
    },
    /// Finds the fold ranges of `documents` as they are at the current revision, for `language` (a name the language selector shows): the functions, methods, types and blocks where the extractor parses the language, the indentation otherwise. The host answers with `Event::FoldRanges` and changes nothing. A document the session doesn't have is left out.
    FindFoldRanges {
        language: String,
        documents: Vec<Document>,
    },
    /// Finds the syntax highlight spans of `documents` as they are at the current revision, for `language` (a name the language selector shows). The host answers with `Event::SyntaxHighlights` and changes nothing. A document the session doesn't have is left out.
    FindSyntaxHighlights {
        language: String,
        documents: Vec<Document>,
    },
    /// Finds the sticky header scope ranges of `documents` as they are at the current revision, for `language` (a name the language selector shows): namespaces/modules, types, functions, methods and blocks where the extractor parses the language, indentation otherwise. The host answers with `Event::Scopes` and changes nothing. A document the session doesn't have is left out.
    FindScopes {
        language: String,
        documents: Vec<Document>,
    },
    /// Starts loading `model` into memory on the shared local AI runtime. Non-blocking; progress and final state arrive via `Event::AiStatus`. If files are missing and `download` is `false`, nothing happens and the request fails with `ErrorKind::NeedsConfirmation`, whose message says what has to be downloaded; the commands that load the model by themselves fail the same way.
    LoadAi {
        model: AiModel,
        download: bool,
    },
    /// Cancels any active local AI download/load and stops the managed local server to free VRAM.
    UnloadAi,
    /// Requests the current `Event::AiStatus` from the shared local AI runtime.
    QueryAiStatus,
    /// Resolves `region` in D using the local AI `model` (loading it automatically if unloaded). Runs asynchronously on a dedicated AI worker thread so editing and navigation stay responsive.
    ResolveConflictWithAi {
        base: Revision,
        region: usize,
        language: String,
        model: AiModel,
    },
    /// Resolves every unresolved conflict region in D using the local AI `model` as a single undoable step. Runs asynchronously on a dedicated AI worker thread.
    ResolveAllConflictsWithAi {
        base: Revision,
        language: String,
        model: AiModel,
    },
    /// Cancels the long-running host job currently executing, if any. The canceled request fails with `ErrorKind::Canceled`. Does nothing when no job is running.
    Cancel,
}


/// Selectable local GGUF code model managed by Kdiff4.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiModel {
    #[default]
    Qwen7B,
    Qwen14B,
}


impl AiModel {
    pub const ALL: [AiModel; 2] = [AiModel::Qwen7B, AiModel::Qwen14B];

    pub fn short_label(&self) -> &'static str {
        match self {
            AiModel::Qwen7B => "7B",
            AiModel::Qwen14B => "14B",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            AiModel::Qwen7B => "Qwen2.5-Coder 7B",
            AiModel::Qwen14B => "Qwen2.5-Coder 14B",
        }
    }

    pub fn filename(&self) -> &'static str {
        match self {
            AiModel::Qwen7B => "qwen2.5-coder-7b-instruct-q4_k_m.gguf",
            AiModel::Qwen14B => "qwen2.5-coder-14b-instruct-q4_k_m.gguf",
        }
    }

    pub fn download_url(&self) -> &'static str {
        match self {
            AiModel::Qwen7B => "https://huggingface.co/Qwen/Qwen2.5-Coder-7B-Instruct-GGUF/resolve/13fb94bfda8c8cf22497dc57b78f391a9acb426a/qwen2.5-coder-7b-instruct-q4_k_m.gguf",
            AiModel::Qwen14B => "https://huggingface.co/Qwen/Qwen2.5-Coder-14B-Instruct-GGUF/resolve/d0a692ef765eefbf2fabb130b3cb2e8917e3d225/qwen2.5-coder-14b-instruct-q4_k_m.gguf",
        }
    }

    pub fn expected_size(&self) -> u64 {
        match self {
            AiModel::Qwen7B => 4_683_073_536,
            AiModel::Qwen14B => 8_988_110_272,
        }
    }

    pub fn sha256(&self) -> &'static str {
        match self {
            AiModel::Qwen7B => "509287f78cb4d4cf6b3843734733b914b2c158e43e22a7f4bf5e963800894d3c",
            AiModel::Qwen14B => "c1e659736d89ac1065fb495330fb824d94001974a4bfa78e7270e43476a8d940",
        }
    }
}


/// Where the loaded model runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiDevice {
    Gpu,
    /// Only some of the layers fit into VRAM; the CPU does the rest, which is slower.
    Split {
        gpu_layers: u32,
        total_layers: u32,
    },
    Cpu,
}


/// Lifecycle state of the shared local AI runtime and model in VRAM.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AiState {
    #[default]
    Unloaded,
    Loading {
        model: AiModel,
        phase: String,
        done: u64,
        total: u64,
    },
    Loaded {
        model: AiModel,
        /// `None` if the runtime didn't say.
        device: Option<AiDevice>,
    },
}


/// Current status broadcast from the shared local AI runtime.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiStatus {
    pub state: AiState,
    pub error: Option<String>,
}


/// What long-running host job a `JobProgress` event belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Open,
    Reload,
    Compare,
    Heuristics,
    FoldRanges,
    SyntaxHighlights,
    Scopes,
    AiResolve,
}


/// Progress of a long-running host job. `total == 0` means the step count is not yet known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProgress {
    pub cause: Option<RequestId>,
    pub job: JobKind,
    pub done: u64,
    pub total: u64,
}


/// Semantic token kind for syntax highlighting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SyntaxKind {
    Comment,
    Keyword,
    Type,
    Function,
    String,
    Number,
    Constant,
    Attribute,
    Property,
}


/// One syntax-highlighted byte range inside a line. Spans of a line are sorted and do not overlap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxSpan {
    pub range: Range<usize>,
    pub kind: SyntaxKind,
}


/// Per line of one document, the non-overlapping syntax spans in byte offsets within the line.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineSyntaxSpans {
    pub lines: Vec<Vec<SyntaxSpan>>,
}


impl LineSyntaxSpans {
    /// Empty for a line out of range.
    pub fn line(&self, line: usize) -> &[SyntaxSpan] {
        self.lines.get(line).map(Vec::as_slice).unwrap_or(&[])
    }
}


/// Incremental character-level diffs computed in the background for a large comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CharDiffsUpdate {
    /// Revision of the snapshot whose comparison these character-level diffs belong to.
    pub snapshot_revision: Revision,
    /// Per source document, `(line_index, runs)` entries to merge into its character-level diffs.
    pub documents: Vec<(Document, Vec<(usize, Vec<CharRun>)>)>,
    /// True on the final update for this comparison.
    pub complete: bool,
}


/// The answer to `FindSyntaxHighlights`: per document, the syntax spans of its lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxHighlights {
    pub cause: Option<RequestId>,
    /// The revision D's highlights were found at.
    pub revision: Revision,
    pub documents: Vec<(Document, LineSyntaxSpans)>,
}


/// The answer to `FindFoldRanges`: per document, its fold ranges sorted by start. A range starts at the header line that stays visible when it is folded; the lines after it up to its end are hidden.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldRanges {
    pub cause: Option<RequestId>,
    /// The revision the ranges of D were found at.
    pub revision: Revision,
    pub documents: Vec<(Document, Vec<Range<usize>>)>,
}


/// The answer to `FindScopes`: per document, its sticky header scopes sorted by start (keeping the longest when two share a start line). Each range starts at the opening declaration line shown in the sticky header and ends one past the scope's last line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scopes {
    pub cause: Option<RequestId>,
    /// The revision the scopes of D were found at.
    pub revision: Revision,
    pub documents: Vec<(Document, Vec<Range<usize>>)>,
}


/// The parser that finds the entities Heuristics Alignment pairs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Extractor {
    #[default]
    TreeSitter,
}


/// What Heuristics Alignment looks for and how it pairs what it found. Similarities are percentages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HeuristicOptions {
    pub extractor: Extractor,
    pub functions: bool,
    pub methods: bool,
    pub types: bool,
    /// Look for the blocks inside functions and methods: conditions, loops, switches with their cases, try statements and lambdas.
    pub blocks: bool,
    /// Pair entities with the same name when the signature changed.
    pub match_names: bool,
    /// Pair entities whose signature and body are similar enough.
    pub match_similar: bool,
    pub signature_similarity: u8,
    pub body_similarity: u8,
    /// Pair the one overload of a name left over after the exact signatures were paired. Otherwise overloads only pair by exact signature.
    pub overload_leftovers: bool,
    /// Align an entity that one document lacks, at an anchor between the entities that surround it in the others, when those are neighbors in that document too.
    pub missing_by_neighbors: bool,
    /// Use the local AI model to pair remaining unmatched entities during Find Matches and auto-resolve remaining conflicts after Apply.
    pub use_ai: bool,
}

impl Default for HeuristicOptions {
    fn default() -> Self {
        HeuristicOptions {
            extractor: Extractor::TreeSitter,
            functions: true,
            methods: true,
            types: false,
            blocks: false,
            match_names: true,
            match_similar: true,
            signature_similarity: 80,
            body_similarity: 50,
            overload_leftovers: false,
            missing_by_neighbors: true,
            use_ai: false,
        }
    }
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EntityKind {
    Function,
    Method,
    Type,
    /// A statement with a body inside a function: condition, loop, switch, case, try, lambda or nested function.
    Block,
}


/// How the parts of a heuristic alignment were paired: the weakest pairing among its documents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchStage {
    Signature,
    Name,
    /// Signature and body similarity, in percent.
    Similar { signature: u8, body: u8 },
    /// Paired by the local AI model.
    Ai,
}


/// One alignment Heuristics Alignment proposes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeuristicMatch {
    pub kind: EntityKind,
    /// Per source document, the qualified name of its entity; `None` where the document lacks it and has an anchor.
    pub names: Vec<Option<String>>,
    /// Per source document, the lines of its entity, or an anchor (empty range).
    pub parts: Vec<Range<usize>>,
    pub stage: MatchStage,
    /// The index in `HeuristicProposal::matches` of the match whose entities hold the entities of this one. Parents come before their children.
    #[serde(default)]
    pub parent: Option<usize>,
    /// Some document has the entity away from where the display order shows it, so its hunk is exchanged.
    pub moved: bool,
}


/// The answer to `ProposeHeuristicAlignments`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeuristicProposal {
    pub cause: Option<RequestId>,
    /// Ordered by position in A.
    pub matches: Vec<HeuristicMatch>,
    /// Per source document, how many entities it has, at any depth.
    pub found: Vec<usize>,
    /// Matches left out because they collide with a mark the user made.
    pub blocked: usize,
    /// Why AI did not pair everything it was asked to. The matches found without it are still there.
    #[serde(default)]
    pub ai_notice: Option<String>,
}

/// Where a navigate command moves the current region. A difference is a region whose hunks are not all equal (or that D hand-edits or leaves unresolved); a conflict is one that needs a decision before auto-resolve can merge it, whether or not D has resolved it since, or any other region left unresolved in D.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Navigation {
    PreviousDifference,
    NextDifference,
    PreviousConflict,
    NextConflict,
}

/// A session with C or an output is a merge and has D; A and B alone are a 2-way diff.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenFiles {
    pub a: PathBuf,
    pub b: PathBuf,
    pub c: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub labels: Labels,
    /// Source documents that may be absent on disk and open as empty text, for added or deleted files in a directory diff.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_missing: Vec<Document>,
}

impl OpenFiles {
    pub fn is_merge(&self) -> bool {
        self.c.is_some() || self.output.is_some()
    }
}

/// Display labels of the source documents, shown instead of nothing next to their paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Labels {
    pub a: Option<String>,
    pub b: Option<String>,
    pub c: Option<String>,
}

impl Labels {
    pub fn get(&self, document: Document) -> Option<&str> {
        match document {
            Document::A => self.a.as_deref(),
            Document::B => self.b.as_deref(),
            Document::C => self.c.as_deref(),
            Document::D => None,
        }
    }
}

/// Replaces a byte range of D's text. `base` is the revision the edit was made on. `region`, when given, is a region without lines in D that the edit goes to: an insertion of whole lines at the region's place, which a position alone can't tell apart from its neighbors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputEdit {
    pub base: Revision,
    pub range: Range<usize>,
    pub text: String,
    #[serde(default)]
    pub region: Option<usize>,
}

/// One replacement of `ReplaceInOutput`: a byte range of D's text and the text to put there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputReplacement {
    pub range: Range<usize>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    pub id: RequestId,
    pub result: Result<(), ProtocolError>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    Snapshot(Snapshot),
    Delta(Delta),
    CurrentRegion(CurrentRegion),
    HeuristicProposal(HeuristicProposal),
    FoldRanges(FoldRanges),
    SyntaxHighlights(SyntaxHighlights),
    Scopes(Scopes),
    Progress(JobProgress),
    CharDiffs(CharDiffsUpdate),
    AiStatus(AiStatus),
}

/// The current region changed by navigation. It does not change the revision: `revision` is the one `region` refers to. Changes of D also make their region current, without this event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentRegion {
    pub revision: Revision,
    pub region: Option<usize>,
    pub cause: Option<RequestId>,
}

/// The change made by one revision. `cause` is the request that made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delta {
    pub revision: Revision,
    pub cause: Option<RequestId>,
    pub change: Change,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Change {
    /// D's text and the regions behind it changed: a hand edit, a choice, an undo or a redo. The first region of `merge` becomes the current region. `modified` says whether D now differs from what was loaded or last saved; undo can bring it back.
    OutputEdited {
        range: Range<usize>,
        text: String,
        modified: bool,
        merge: MergeUpdate,
    },
    OutputPathChanged(Option<PathBuf>),
    OutputSaved(PathBuf),
    OutputEolChanged(EolChoice),
    /// The alignment marks changed. The comparison did not, so regions and rows stay as they were.
    AlignmentsChanged(Alignments),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostMessage {
    Response(Response),
    Event(Event),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: Revision,
    pub documents: Vec<DocumentText>,
    /// D; present for merges.
    pub output: Option<OutputDocument>,
    pub comparison: Comparison,
    /// The comparison engine that computed `comparison`.
    pub engine: EngineCapabilities,
    /// Per region of `comparison`, its merge state; empty without D.
    pub merge: Vec<RegionMerge>,
    /// The options `comparison` was computed with.
    pub options: ComparisonOptions,
    /// The region navigation is at, if any.
    pub current_region: Option<usize>,
    /// Per source document, in `documents` order, the character-level diff of its lines. Rows depend only on the comparison, so D's edits never change them.
    pub char_diffs: Vec<LineCharRuns>,
    /// The alignment marks and whether the comparison is up to date with them.
    pub alignments: Alignments,
}

/// Where a mark stands after the last Apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarkStatus {
    /// Part of the alignments the current comparison was computed with.
    Applied,
    /// Part of a complete alignment that Apply would put into effect.
    Pending,
    /// Its number is not marked in every source document, so Apply ignores it.
    Unmatched,
}

/// One source document's share of a manual alignment, as the user marked it. Marks with the same number in every source document are aligned with each other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlignmentMark {
    pub document: Document,
    pub number: u32,
    /// The marked lines. An empty range is an anchor: the position before that line.
    pub lines: Range<usize>,
    pub status: MarkStatus,
    /// Set when its alignment shows the hunk away from its place in the document: the number of the alignment whose hunk is shown where this one was. Taken from the applied alignments when `status` is `Applied`, from where the alignment would be shown otherwise.
    #[serde(default)]
    pub replaced_by: Option<u32>,
    /// Made by Heuristics Alignment, which replaces these marks when it runs again.
    #[serde(default)]
    pub heuristic: bool,
}

impl AlignmentMark {
    pub fn is_anchor(&self) -> bool {
        self.lines.is_empty()
    }

    pub fn is_moved(&self) -> bool {
        self.replaced_by.is_some()
    }
}

/// Every mark, ordered by document and number.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alignments {
    pub marks: Vec<AlignmentMark>,
    /// The marks give other alignments than the comparison was computed with, so Apply would compare again.
    pub changed: bool,
    /// Every complete alignment that some document has in another place than the others, with the places it could be shown at, ordered by number.
    #[serde(default)]
    pub insets: Vec<InsetChoice>,
    /// Set only in the answer to a mark: the alignment that mark completed, when it is an inset and the user should say where to show it. It is shown at the option that fits the documents best until then.
    #[serde(default)]
    pub ask: Option<u32>,
}

/// Where an alignment that the documents disagree on can be shown.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsetChoice {
    pub number: u32,
    /// The index in `options` of where it is shown now.
    pub current: usize,
    /// Each way to show it: one per set of documents that keep their order. The documents that don't are the ones whose hunk moves.
    pub options: Vec<InsetOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InsetOption {
    /// The place in the display order of the other alignments, counting from 0 at the top: the `slot` of `PlaceAlignment`.
    pub slot: usize,
    /// The alignments shown right above and right below that place.
    pub above: Option<u32>,
    pub below: Option<u32>,
    /// The documents whose hunk is moved there.
    pub moved: Vec<Document>,
}

impl Alignments {
    pub fn of(&self, document: Document) -> impl Iterator<Item = &AlignmentMark> {
        self.marks.iter().filter(move |mark| mark.document == document)
    }
}

/// Per line of one source document, the char runs of the line in its row; empty for a line whose row has no differences.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineCharRuns {
    pub lines: Vec<Vec<CharRun>>,
}

impl LineCharRuns {
    /// Empty for a line out of range.
    pub fn line(&self, line: usize) -> &[CharRun] {
        self.lines.get(line).map(Vec::as_slice).unwrap_or(&[])
    }
}

/// Which hunks of a region D takes its lines from, in this order; or none yet. An empty list is a deliberate choice of no lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Choice {
    Unresolved,
    Hunks(Vec<Document>),
}

/// The merge state of one region.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionMerge {
    pub choice: Choice,
    /// D's lines of this region were changed by hand; they replace the lines of the choice.
    pub edited: bool,
    /// D's lines of this region were resolved by the local AI model.
    #[serde(default)]
    pub ai_resolved: bool,
    /// How many lines of D this region contributes.
    pub output_lines: usize,
}

impl RegionMerge {
    /// An unresolved conflict: no choice, no hand edits, and not resolved by AI. D can't be saved while one exists.
    pub fn is_unresolved(&self) -> bool {
        self.choice == Choice::Unresolved && !self.edited && !self.ai_resolved
    }
}

/// Regions `at..at + removed` were replaced by `regions`, with their merge states in `merge`. Usually the same number of regions; fewer when an edit joined them, more when an undo split them again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeUpdate {
    pub at: usize,
    pub removed: usize,
    pub regions: Vec<Region>,
    pub merge: Vec<RegionMerge>,
}

/// D's text uses `\n` line ends; the EOL style is applied when it is saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDocument {
    pub path: Option<PathBuf>,
    pub text: String,
    /// Changed since it was loaded or last saved.
    pub modified: bool,
    /// The line ending style D is saved with.
    pub eol: EolChoice,
}

/// The line ending style of D. It is a conflict while the source documents disagree and nobody has chosen; D can't be saved then.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EolChoice {
    Style(EolStyle),
    Conflict,
}

impl Default for EolChoice {
    fn default() -> Self {
        EolChoice::Style(EolStyle::Lf)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum EolStyle {
    #[default]
    Lf,
    CrLf,
    Cr,
}

impl EolStyle {
    pub fn terminator(&self) -> &'static str {
        match self {
            EolStyle::Lf => "\n",
            EolStyle::CrLf => "\r\n",
            EolStyle::Cr => "\r",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentText {
    pub document: Document,
    pub path: PathBuf,
    pub label: Option<String>,
    /// The most frequent line terminator; `None` when the text has none, so it has no style to tell.
    pub eol: Option<EolStyle>,
    pub text: String,
    /// Byte ranges into `text`, without line terminators.
    pub lines: Vec<Range<usize>>,
    /// True when this source opened with `allow_missing`, so reopening or reloading treats a missing file as empty.
    #[serde(default)]
    pub allow_missing: bool,
}

impl DocumentText {
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }

    /// Returns an empty string for an index or range that doesn't fit the text.
    pub fn line(&self, index: usize) -> &str {
        self.lines.get(index).and_then(|range| self.text.get(range.clone())).unwrap_or("")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    Io,
    InvalidRequest,
    Canceled,
    /// A comparison engine failed or returned a result that broke the rules.
    Engine,
    /// The command would discard work in D. Send it again with `confirmed` set once the user agreed.
    NeedsConfirmation,
    /// The source documents disagree on the line ending style and none was chosen for D. Send `SetOutputEol` first.
    EolConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct ProtocolError {
    pub kind: ErrorKind,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document_text(text: &str, lines: Vec<Range<usize>>) -> DocumentText {
        DocumentText {
            document: Document::A,
            path: PathBuf::from("a.txt"),
            label: None,
            eol: Some(EolStyle::Lf),
            text: text.to_string(),
            lines,
            allow_missing: false,
        }
    }

    #[test]
    fn line_returns_text_of_range() {
        let text = document_text("one\ntwo", vec![0..3, 4..7]);
        assert_eq!(text.line_count(), 2);
        assert_eq!(text.line(0), "one");
        assert_eq!(text.line(1), "two");
    }

    #[test]
    fn line_out_of_bounds_is_empty() {
        let text = document_text("one", vec![0..3, 2..10]);
        assert_eq!(text.line(1), "");
        assert_eq!(text.line(5), "");
    }

    #[test]
    fn merge_needs_c_or_output() {
        let mut files = OpenFiles {
            a: PathBuf::from("a"),
            b: PathBuf::from("b"),
            ..OpenFiles::default()
        };
        assert!(!files.is_merge());
        files.output = Some(PathBuf::from("d"));
        assert!(files.is_merge());
        files.output = None;
        files.c = Some(PathBuf::from("c"));
        assert!(files.is_merge());
    }

    #[test]
    fn labels_by_document() {
        let labels = Labels {
            a: Some("Base".to_string()),
            b: None,
            c: Some("Remote".to_string()),
        };
        assert_eq!(labels.get(Document::A), Some("Base"));
        assert_eq!(labels.get(Document::B), None);
        assert_eq!(labels.get(Document::C), Some("Remote"));
        assert_eq!(labels.get(Document::D), None);
    }

    #[test]
    fn eol_terminators() {
        assert_eq!(EolStyle::Lf.terminator(), "\n");
        assert_eq!(EolStyle::CrLf.terminator(), "\r\n");
        assert_eq!(EolStyle::Cr.terminator(), "\r");
    }

    #[test]
    fn unresolved_means_no_choice_and_no_edits() {
        let state = |choice, edited| RegionMerge { choice, edited, ai_resolved: false, output_lines: 0 };
        assert!(state(Choice::Unresolved, false).is_unresolved());
        assert!(!state(Choice::Unresolved, true).is_unresolved());
        assert!(!state(Choice::Hunks(Vec::new()), false).is_unresolved());
        assert!(!state(Choice::Hunks(vec![Document::B]), false).is_unresolved());
        let ai_state = RegionMerge { choice: Choice::Unresolved, edited: false, ai_resolved: true, output_lines: 1 };
        assert!(!ai_state.is_unresolved());
    }

    #[test]
    fn ai_model_defaults_to_7b_with_distinct_metadata() {
        assert_eq!(AiModel::default(), AiModel::Qwen7B);
        assert_eq!(AiModel::Qwen14B.short_label(), "14B");
        assert_eq!(AiModel::Qwen7B.short_label(), "7B");
        assert_ne!(AiModel::Qwen14B.filename(), AiModel::Qwen7B.filename());
        assert!(AiModel::Qwen14B.download_url().starts_with("https://huggingface.co/"));
        assert!(AiModel::Qwen7B.download_url().starts_with("https://huggingface.co/"));
        assert!(AiModel::Qwen14B.expected_size() > AiModel::Qwen7B.expected_size());
    }

    #[test]
    fn heuristic_options_use_ai_defaults_false() {
        assert!(!HeuristicOptions::default().use_ai);
    }

    fn mark(document: Document, number: u32, lines: Range<usize>) -> AlignmentMark {
        AlignmentMark {
            document,
            number,
            lines,
            status: MarkStatus::Pending,
            replaced_by: None,
            heuristic: false,
        }
    }

    #[test]
    fn an_empty_mark_is_an_anchor() {
        assert!(mark(Document::A, 1, 3..3).is_anchor());
        assert!(!mark(Document::A, 1, 3..4).is_anchor());
    }

    #[test]
    fn alignments_are_listed_per_document() {
        let alignments = Alignments {
            marks: vec![mark(Document::A, 1, 0..1), mark(Document::B, 1, 2..4), mark(Document::B, 2, 5..5)],
            changed: true,
            ..Alignments::default()
        };
        let numbers = |document| -> Vec<u32> { alignments.of(document).map(|mark| mark.number).collect() };
        assert_eq!(numbers(Document::A), [1]);
        assert_eq!(numbers(Document::B), [1, 2]);
        assert!(numbers(Document::C).is_empty());
    }

    #[test]
    fn document_letters() {
        let letters: Vec<&str> = Document::ALL.iter().map(|document| document.letter()).collect();
        assert_eq!(letters, ["A", "B", "C", "D"]);
    }
}
