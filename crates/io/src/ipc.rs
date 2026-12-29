//! IPC files for saved plans.

use std::io::Write;

use arrow_array::RecordBatch;
use arrow_schema::{ArrowError, Schema};

/// A saved-plan IPC file writer.
pub struct IpcFileWriter<W: Write>(arrow_ipc::writer::FileWriter<W>);

impl<W: Write> IpcFileWriter<W> {
    /// Start a file at the sink's current position.
    ///
    /// # Errors
    ///
    /// Returns an Arrow or I/O error while writing the schema.
    pub fn try_new(sink: W, schema: &Schema) -> Result<Self, ArrowError> {
        arrow_ipc::writer::FileWriter::try_new(sink, schema).map(Self)
    }

    /// Write a saved-plan record batch.
    ///
    /// # Errors
    ///
    /// Returns an Arrow or I/O error while encoding the batch.
    pub fn write(&mut self, batch: &RecordBatch) -> Result<(), ArrowError> {
        self.0.write(batch)
    }

    /// Write the footer and flush the sink.
    ///
    /// # Errors
    ///
    /// Returns an I/O error while completing the file.
    pub fn finish(&mut self) -> Result<(), ArrowError> {
        self.0.finish()
    }

    /// Finish the file and return its sink.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be completed.
    pub fn into_inner(self) -> Result<W, ArrowError> {
        self.0.into_inner()
    }
}
