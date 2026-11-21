mod header;
mod metadata;
mod read;

pub use header::{Header, VERSION_MAJOR, VERSION_MINOR};
pub use metadata::{
    ConditionValue, EnumValue, Metadata, ModeEntry, ModeGroup, ModeOption, OptionType, OptionValue,
    Permission, Scope, ShowWhen, SourceFile, StoredValue, resolve_options,
};
pub use read::{mode_file, read_mode_metadata, read_source_file};
