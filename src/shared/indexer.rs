use super::config::get_config;
use super::models::ConversationEntry;
use anyhow::Result;
use std::path::Path;
use tantivy::schema::{FAST, Field, INDEXED, STORED, STRING, Schema, SchemaBuilder, TEXT};
use tantivy::{Index, IndexWriter, Term, doc};

/// Searchable segments from which waiting on merges earns a notice.
const MERGE_NOTICE_SEGMENTS: usize = 100;

pub struct IndexFields {
    pub uuid_field: Field,
    pub parent_uuid_field: Field,
    pub content_field: Field,
    pub project_field: Field,
    pub session_field: Field,
    pub timestamp_field: Field,
    pub message_type_field: Field,
    pub model_field: Field,
    pub technologies_field: Field,
    pub code_languages_field: Field,
    pub tools_mentioned_field: Field,
    pub has_code_field: Field,
    pub has_error_field: Field,
    pub cwd_field: Field,
    pub sequence_num_field: Field,
    pub is_sidechain_field: Field,
    pub agent_id_field: Field,
    pub source_file_field: Field,
}

impl IndexFields {
    /// Resolve every field the indexer writes from an already-built schema.
    pub fn from_schema(schema: &Schema) -> Result<Self> {
        Ok(IndexFields {
            uuid_field: schema.get_field("uuid")?,
            parent_uuid_field: schema.get_field("parent_uuid")?,
            content_field: schema.get_field("content")?,
            project_field: schema.get_field("project")?,
            session_field: schema.get_field("session_id")?,
            timestamp_field: schema.get_field("timestamp")?,
            message_type_field: schema.get_field("message_type")?,
            model_field: schema.get_field("model")?,
            technologies_field: schema.get_field("technologies")?,
            code_languages_field: schema.get_field("code_languages")?,
            tools_mentioned_field: schema.get_field("tools_mentioned")?,
            has_code_field: schema.get_field("has_code")?,
            has_error_field: schema.get_field("has_error")?,
            cwd_field: schema.get_field("cwd")?,
            sequence_num_field: schema.get_field("sequence_num")?,
            is_sidechain_field: schema.get_field("is_sidechain")?,
            agent_id_field: schema.get_field("agent_id")?,
            source_file_field: schema.get_field("source_file")?,
        })
    }
}

/// Indexing threads of a writer; all of them share the configured heap.
#[derive(Debug, Clone, Copy)]
pub enum WriterThreads {
    /// Tantivy's default: one per core up to its cap, fewer if the heap is small.
    PerCore,
    /// Only the index service (Linux) and the tests pin a thread count.
    #[cfg(any(target_os = "linux", test))]
    Fixed(usize),
}

impl WriterThreads {
    fn writer(self, index: &Index) -> Result<IndexWriter> {
        let heap = get_config().get_writer_heap_size();
        Ok(match self {
            Self::PerCore => index.writer(heap)?,
            #[cfg(any(target_os = "linux", test))]
            Self::Fixed(threads) => index.writer_with_num_threads(threads, heap)?,
        })
    }
}

pub struct SearchIndexer {
    writer: IndexWriter,
    fields: IndexFields,
    /// Tantivy schedules merges only on a commit, so a writer that never
    /// committed has nothing to wait on.
    committed: bool,
}

impl SearchIndexer {
    /// Create the canonical schema - single source of truth
    pub fn build_schema() -> (Schema, IndexFields) {
        let mut schema_builder = SchemaBuilder::default();

        // Primary key for deduplication
        let uuid_field = schema_builder.add_text_field("uuid", TEXT | STORED | FAST);
        let parent_uuid_field = schema_builder.add_text_field("parent_uuid", TEXT | STORED | FAST);

        let content_field = schema_builder.add_text_field("content", TEXT | STORED);
        let project_field = schema_builder.add_text_field("project", TEXT | STORED | FAST);
        let session_field = schema_builder.add_text_field("session_id", TEXT | STORED | FAST);
        let timestamp_field = schema_builder.add_date_field("timestamp", INDEXED | STORED | FAST);
        let message_type_field =
            schema_builder.add_text_field("message_type", TEXT | STORED | FAST);
        let model_field = schema_builder.add_text_field("model", TEXT | STORED | FAST);
        let technologies_field =
            schema_builder.add_text_field("technologies", TEXT | STORED | FAST);
        let code_languages_field =
            schema_builder.add_text_field("code_languages", TEXT | STORED | FAST);
        let tools_mentioned_field =
            schema_builder.add_text_field("tools_mentioned", TEXT | STORED | FAST);
        let has_code_field = schema_builder.add_bool_field("has_code", INDEXED | STORED | FAST);
        let has_error_field = schema_builder.add_bool_field("has_error", INDEXED | STORED | FAST);
        let cwd_field = schema_builder.add_text_field("cwd", TEXT | STORED | FAST);
        let sequence_num_field =
            schema_builder.add_u64_field("sequence_num", INDEXED | STORED | FAST);
        let is_sidechain_field =
            schema_builder.add_bool_field("is_sidechain", INDEXED | STORED | FAST);
        let agent_id_field = schema_builder.add_text_field("agent_id", TEXT | STORED | FAST);
        // Raw untokenized field: exact delete-by-path without tokenization edge cases.
        let source_file_field = schema_builder.add_text_field("source_file", STRING | STORED);

        let schema = schema_builder.build();
        let fields = IndexFields {
            uuid_field,
            parent_uuid_field,
            content_field,
            project_field,
            session_field,
            timestamp_field,
            message_type_field,
            model_field,
            technologies_field,
            code_languages_field,
            tools_mentioned_field,
            has_code_field,
            has_error_field,
            cwd_field,
            sequence_num_field,
            is_sidechain_field,
            agent_id_field,
            source_file_field,
        };

        (schema, fields)
    }

    /// Validate that an existing index matches our expected schema
    pub fn validate_schema(index_path: &Path) -> Result<bool> {
        let index = Index::open_in_dir(index_path)?;
        let actual_schema = index.schema();

        let required_fields = [
            "uuid",
            "content",
            "project",
            "session_id",
            "timestamp",
            "message_type",
            "model",
            "source_file",
        ];

        for field_name in required_fields {
            if actual_schema
                .get_field(field_name)
                .is_err()
            {
                return Ok(false);
            }
        }

        Ok(true)
    }

    pub fn new(index_path: &Path) -> Result<Self> {
        Self::create_with(index_path, WriterThreads::PerCore)
    }

    pub fn open(index_path: &Path) -> Result<Self> {
        Self::open_with(index_path, WriterThreads::PerCore)
    }

    /// Create a fresh index at `index_path` with a writer of `threads`.
    pub fn create_with(index_path: &Path, threads: WriterThreads) -> Result<Self> {
        let (schema, fields) = Self::build_schema();

        std::fs::create_dir_all(index_path)?;
        let index = Index::create_in_dir(index_path, schema)?;
        let writer = threads.writer(&index)?;

        Ok(Self {
            writer,
            fields,
            committed: false,
        })
    }

    /// Open the index at `index_path` with a writer of `threads`.
    pub fn open_with(index_path: &Path, threads: WriterThreads) -> Result<Self> {
        let index = Index::open_in_dir(index_path)?;
        let fields = IndexFields::from_schema(&index.schema())?;
        let writer = threads.writer(&index)?;

        Ok(Self {
            writer,
            fields,
            committed: false,
        })
    }

    /// Delete all documents from a specific source JSONL file before re-indexing.
    /// Uses exact match on the raw STRING field — unambiguous even when multiple
    /// files share the same sessionId (main + subagent transcripts).
    pub fn delete_source_file(&mut self, source_file: &str) {
        let term = Term::from_field_text(
            self.fields
                .source_file_field,
            source_file,
        );
        self.writer
            .delete_term(term);
    }

    pub fn index_conversations(
        &mut self,
        entries: Vec<ConversationEntry>,
        source_file: &str,
    ) -> Result<()> {
        for entry in entries {
            let doc = doc!(
                self.fields.uuid_field => entry.uuid,
                self.fields.parent_uuid_field => entry.parent_uuid.unwrap_or_default(),
                self.fields.content_field => entry.content,
                self.fields.project_field => entry.project_path,
                self.fields.session_field => entry.session_id,
                self.fields.timestamp_field => tantivy::DateTime::from_timestamp_millis(entry.timestamp.timestamp_millis()),
                self.fields.message_type_field => entry.message_type.to_string(),
                self.fields.model_field => entry.model.unwrap_or_else(|| "unknown".to_string()),
                self.fields.technologies_field => entry.technologies.join(" "),
                self.fields.code_languages_field => entry.code_languages.join(" "),
                self.fields.tools_mentioned_field => entry.tools_mentioned.join(" "),
                self.fields.has_code_field => entry.has_code,
                self.fields.has_error_field => entry.has_error,
                self.fields.cwd_field => entry.cwd.unwrap_or_else(|| "unknown".to_string()),
                self.fields.sequence_num_field => entry.sequence_num as u64,
                self.fields.is_sidechain_field => entry.is_sidechain,
                self.fields.agent_id_field => entry.agent_id.unwrap_or_default(),
                self.fields.source_file_field => source_file.to_string(),
            );

            self.writer
                .add_document(doc)?;
        }

        Ok(())
    }

    pub fn commit(&mut self) -> Result<()> {
        self.writer
            .commit()?;
        self.committed = true;
        Ok(())
    }

    /// Segments a reader opening the index now would search.
    pub fn searchable_segments(&self) -> Result<usize> {
        Ok(self
            .writer
            .index()
            .searchable_segment_ids()?
            .len())
    }

    /// A notice worth printing before a merge backlog of this size is waited on.
    pub fn merge_notice(&self) -> Result<Option<String>> {
        if !self.committed {
            return Ok(None);
        }
        let segments = self.searchable_segments()?;
        Ok((segments >= MERGE_NOTICE_SEGMENTS)
            .then(|| format!("merging {segments} index segments, this can take a minute")))
    }

    /// Close the writer once the merges it scheduled have landed. Dropping it
    /// instead kills them: tantivy discards a merge whose writer is gone.
    pub fn wait_merging(self) -> Result<()> {
        self.writer
            .wait_merging_threads()?;
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    pub fn set_merge_policy(&self, policy: Box<dyn tantivy::indexer::MergePolicy>) {
        self.writer
            .set_merge_policy(policy);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::models::EntryBuilder;
    use tantivy::indexer::NoMergePolicy;
    use tempfile::TempDir;

    fn add_one(indexer: &mut SearchIndexer, i: usize) {
        let entry = EntryBuilder::new(&format!("u{i}"), &format!("s{i}"))
            .content("hello")
            .build();
        indexer
            .index_conversations(vec![entry], &format!("f{i}.jsonl"))
            .unwrap();
    }

    #[test]
    fn merge_notice_needs_a_commit_by_this_writer() {
        let temp = TempDir::new().unwrap();
        let mut backlog = SearchIndexer::new(temp.path()).unwrap();
        backlog.set_merge_policy(Box::new(NoMergePolicy));
        for i in 0..MERGE_NOTICE_SEGMENTS {
            add_one(&mut backlog, i);
            backlog
                .commit()
                .unwrap();
        }
        drop(backlog);

        let mut indexer = SearchIndexer::open(temp.path()).unwrap();
        assert_eq!(
            indexer
                .merge_notice()
                .unwrap(),
            None
        );
        add_one(&mut indexer, MERGE_NOTICE_SEGMENTS);
        indexer
            .commit()
            .unwrap();
        let notice = indexer
            .merge_notice()
            .unwrap()
            .expect("a committing writer over a backlog gets the notice");
        assert!(notice.starts_with("merging "), "{notice}");
    }
}
