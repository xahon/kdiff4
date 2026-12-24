pub mod engine;
mod messages;
mod transport;

pub use messages::{
    AiDevice, AiModel, AiState, AiStatus, AlignmentMark, Alignments, Change, CharDiffsUpdate, Choice, Command, CurrentRegion, Delta, Document, DocumentText, EntityKind, EolChoice, EolStyle, ErrorKind, Event,
    Extractor, FoldRanges, HeuristicMatch, HeuristicOptions, HeuristicProposal, HostMessage, InsetChoice, InsetOption, JobKind, JobProgress, Labels, LineCharRuns, LineSyntaxSpans, MatchStage,
    MarkStatus, MergeUpdate, Navigation, OpenFiles, OutputDocument, OutputEdit, OutputReplacement, ProtocolError, RegionMerge, Request, RequestId, Response, Revision, Scopes, Snapshot,
    SyntaxHighlights, SyntaxKind, SyntaxSpan,
};
pub use transport::{Client, HostEndpoint, HostSender, TransportError, Waker, in_process};
