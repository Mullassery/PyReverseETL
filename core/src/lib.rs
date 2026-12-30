pub mod activation;
pub mod adapters;
pub mod canonical;
pub mod cdc;
pub mod connectors;
pub mod consent;
pub mod destination;
pub mod dlq;
pub mod entity;
pub mod erasure;
pub mod error;
pub mod executor;
pub mod governance;
pub mod idempotency;
pub mod lineage;
pub mod observability;
pub mod pipeline;
pub mod pystreampdf;
pub mod pystreamxl;
pub mod sources;
pub mod statguardian;
pub mod storage;
pub mod streaming;
pub mod sync;
pub mod testing;
pub mod transformers;
pub mod workflow;

pub use activation::Activation;
pub use adapters::{AuthMethod, BatchResult, DestinationAdapter, FieldMapping, OperationResult};
pub use cdc::{
    Change, ChangeDetector, ChangeLog, ChangeLogEntry, ChangeType, Checkpoint, CheckpointManager,
};
pub use destination::Destination;
pub use dlq::{DeadLetter, DeadLetterQueue};
pub use entity::Entity;
pub use error::{Error, Result};
pub use executor::{
    execute_sync, replay_dead_letters, DestinationSpec, ExecuteOptions, ExecutionResult,
    ReplayResult, SourceSpec,
};
pub use lineage::{LineageEdge, LineageGraph, LineageNode, LineageNodeKind, LineageStore};
pub use observability::{
    init_otel, launch_dashboard, DashboardConfig, MetricsCollector, MetricsHistory, MetricsServer,
    MetricsSnapshot, Platform, SyncContext, SyncLogger, SyncMetrics, SyncTracer, TraceSpan,
    TraceSummary,
};
pub use pipeline::{
    ActivationPipeline, BackpressureManager, LatencyTracker, PipelineMetrics, PipelineStatus,
};
pub use pystreampdf::{ExtractedData, ExtractionMode, PyStreamPDFConfig, PyStreamPDFSource};
pub use pystreamxl::{PyStreamXLAccessMethod, PyStreamXLConfig, PyStreamXLSource};
pub use sources::{
    ChangePoller, EventSourceConnector, KafkaConfig, KafkaMessage, KafkaSource, PollResult,
    PollingConfig, PollingMetrics, SharedPollingState, SyncFrequency,
};
pub use statguardian::{StatGuardianConfig, ValidationGate, ValidationResult, ValidationStatus};
pub use storage::Repository;
pub use streaming::{Event, EventHandler, EventProcessor, EventSource, EventType};
pub use sync::{SyncEngine, SyncRecord, SyncRun, SyncStatus};
pub use transformers::{
    SparkConfig, SparkJobResult, SparkTransformer, TransformationConfig, TransformationPipeline,
    TransformationResult, TransformationStage, TransformationStatus, Transformer,
};
pub use workflow::Workflow;
