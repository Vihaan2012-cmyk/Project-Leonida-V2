use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

/// Builds and runs the Leonida PC port from your own copy of the game. With no command, opens the window.
#[derive(Debug, Parser)]
#[command(name = "leonida", version)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Open the Leonida window.
    Ui,
    /// Work with the game's shaders.
    Shaders(ShadersArgs),
    /// Read the game executable's structure and code without running it.
    Exe(ExeArgs),
    /// Check that every game file is there and the right size; with --full, that its contents are right too.
    Check(CheckArgs),
    /// Show or reset the settings in the Config folder.
    Config(ConfigArgs),
    /// Run the game executable, or with --dry-run only show how its imports would be provided.
    Run(RunArgs),
    /// Look at every file in the game folder for signs of tampering, without running or loading anything.
    Triage(TriageArgs),
    /// Gather the boot trace and your settings into Output/report, to send for diagnosis.
    Report(BootReportArgs),
    /// Convert game behaviour data (binary XML, string tables) to readable text and back.
    Systems(SystemsArgs),
    /// Translate every shader, keep the results in the shader database and build each distinct pipeline once into the pipeline cache.
    Pipelines(PipelinesArgs),
    /// The nudity filter: find what to hide.
    Content(ContentArgs),
    /// List the packages in Mods/ and the contested files between them.
    Mods(ModsArgs),
    /// Index and look up the resources inside the game's archives.
    Assets(AssetsArgs),
}

#[derive(Debug, Args)]
pub struct PipelinesArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// How many shaders the driver builds at once. Each large shader can take several gigabytes to build.
    #[arg(long, default_value_t = 1)]
    pub jobs: usize,
    /// Stop after this many shader containers.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Print each program with its size and how long the driver took.
    #[arg(long)]
    pub each: bool,
    /// Build only the pipelines the game drew with in earlier sessions (`pipelines-used`), from the descriptions
    /// it created them with (`pipelines-seen`), instead of every program of the game.
    #[arg(long)]
    pub used: bool,
    /// Only containers of this stage: ps, vs, gs, ms or cs.
    #[arg(long)]
    pub stage: Option<String>,
    /// Only containers whose name contains this text.
    #[arg(long)]
    pub name: Option<String>,
    /// Where leonida.db and the pipeline cache are.
    #[arg(long, default_value = "Output")]
    pub output: PathBuf,
    /// A folder of <hash>.spv files that replace generated shaders. May be given more than once; the first match wins.
    #[arg(long = "overrides")]
    pub overrides: Vec<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ContentArgs {
    #[command(subcommand)]
    pub command: ContentCommand,
}

#[derive(Debug, Subcommand)]
pub enum ContentCommand {
    /// Find the resources that show nudity and write the blocklist to OUTPUT. Reads archives, changes nothing.
    Scan(ContentScanArgs),
}

#[derive(Debug, Args)]
pub struct ContentScanArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// An archive to read, relative to the game folder. Repeat for several. Default: packs.rpf and
    /// pack/core_restofworld/core_restofworld.rpf (levels.rpf adds the mannequins and takes much longer).
    #[arg(long = "archive")]
    pub archives: Vec<String>,
    /// Start reading at this byte offset instead of the start of the data area, for a quick sample.
    #[arg(long)]
    pub start: Option<u64>,
    /// Only read this many bytes of each archive, for a quick sample.
    #[arg(long)]
    pub limit: Option<u64>,
    /// Decoded ped catalogues (JSON from a catalogue decoder) to derive replacements and texture rules from.
    #[arg(long)]
    pub catalogues: Option<PathBuf>,
    /// Where Leonida writes what it makes. The blocklist goes to <OUTPUT>/content-blocklist.json.
    #[arg(long, default_value = "Output")]
    pub output: PathBuf,
    /// Leonida.toml, to report whether nudity is set to block or allow.
    #[arg(long, default_value = "Config/leonida.toml")]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct ModsArgs {
    /// Leonida's folder, the one holding Mods/ and Config/.
    #[arg(long, global = true, default_value = ".")]
    pub root: PathBuf,
    /// The game version packages are checked against. Defaults to the newest version Leonida knows.
    #[arg(long, global = true)]
    pub game_version: Option<String>,
    /// Leonida's own fixes package. Defaults to Fixes/ in the root when that folder exists.
    #[arg(long, global = true)]
    pub fixes: Option<PathBuf>,
    #[command(subcommand)]
    pub command: ModsCommand,
}

#[derive(Debug, Subcommand)]
pub enum ModsCommand {
    /// Every package in load order, lowest priority first, and why any package does not load.
    List,
    /// Every file two or more packages provide, and which one wins.
    Conflicts {
        /// The game folder. When given, files that packages replace from the base game are listed too.
        #[arg(long)]
        game: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
pub struct AssetsArgs {
    /// Where Leonida keeps what it makes; the index is `leonida.db` in this folder.
    #[arg(long, global = true, default_value = "Output")]
    pub output: PathBuf,
    #[command(subcommand)]
    pub command: AssetsCommand,
}

#[derive(Debug, Subcommand)]
pub enum AssetsCommand {
    /// Find every resource in the game's archives and write the index. Reads the whole game: it takes a long time.
    Index(IndexArgs),
    /// List resources from the index.
    List(ListArgs),
}

#[derive(Debug, Args)]
pub struct IndexArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Only archives whose path contains this text.
    #[arg(long)]
    pub only: Option<String>,
    /// How many archives are read at once.
    #[arg(long, default_value_t = 2)]
    pub jobs: usize,
}

#[derive(Debug, Args)]
pub struct ListArgs {
    /// Only this type: a name from the index summary or a magic such as 0DRP.
    #[arg(long = "type")]
    pub kind: Option<String>,
    /// Only resources whose recovered name or archive path contains this text, or that have this name hash or
    /// content hash.
    #[arg(long)]
    pub find: Option<String>,
    /// Most resources to list.
    #[arg(long, default_value_t = 100)]
    pub limit: usize,
}

#[derive(Debug, Args)]
pub struct BootReportArgs {
    /// Where Leonida writes what it makes; the trace is read from <OUTPUT>/boot and the report written to
    /// <OUTPUT>/report.
    #[arg(long, default_value = "Output")]
    pub output: PathBuf,
    /// The folder the settings files are in.
    #[arg(long, default_value = "Config")]
    pub config: PathBuf,
}

#[derive(Debug, Args)]
pub struct TriageArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Write the report here instead of printing it.
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Another file in the game folder to look at instead of the executable, such as one of its DLLs.
    #[arg(long)]
    pub file: Option<String>,
    /// List how every import would be provided, without running anything.
    #[arg(long)]
    pub dry_run: bool,
    /// Really start the game. Without it, `run` refuses, so nothing starts the game by accident.
    #[arg(long)]
    pub start_the_game: bool,
    /// With --dry-run, also list every function each DLL provides.
    #[arg(long)]
    pub all: bool,
    /// Record every import called, every file named, every graphics method missing and any crash, in
    /// OUTPUT/boot.
    #[arg(long)]
    pub trace: bool,
    /// Where Leonida writes what it makes while running. Defaults to `output_folder` in Config/leonida.toml.
    #[arg(long)]
    pub output: Option<PathBuf>,
    /// The folder with leonida.toml, graphics.toml, input.toml and mods.toml.
    #[arg(long, default_value = config::DEFAULT_DIR)]
    pub config: PathBuf,
    /// Hold the frame rate to console, uncapped, vsync or a number of frames per second, instead of what
    /// graphics.toml says.
    #[arg(long)]
    pub frame_limit: Option<String>,
}

#[derive(Debug, Args)]
pub struct CheckArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Also read every file and compare it with the known copy. Slow: it reads the whole game.
    #[arg(long)]
    pub full: bool,
}

#[derive(Debug, Args)]
pub struct ExeArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long, global = true)]
    pub game: Option<PathBuf>,
    /// Analyse another image of the game folder instead of the executable: the one whose file name starts with this
    /// text (case-insensitive), e.g. `bink`. Read as data only.
    #[arg(long, global = true)]
    pub image: Option<String>,
    #[command(subcommand)]
    pub command: ExeCommand,
}

#[derive(Debug, Subcommand)]
pub enum ExeCommand {
    /// Headers, sections and table sizes.
    Info,
    /// Every imported function, by DLL.
    Imports {
        /// Only DLLs whose name contains this text.
        #[arg(long)]
        dll: Option<String>,
    },
    /// Everything the executable could use to reach the network. Leonida blocks all of it.
    Network,
    /// Functions from the exception table, largest first.
    Functions {
        /// How many to list.
        #[arg(long, default_value_t = 40)]
        top: usize,
    },
    /// Disassemble the function containing an address (hex RVA or virtual address).
    Disasm {
        address: String,
        /// Most instructions to print.
        #[arg(long, default_value_t = 400)]
        limit: usize,
        /// Disassemble from the address up to this one instead of the whole function (code the exception table
        /// does not cover, or code of a function split in several pieces).
        #[arg(long)]
        end: Option<String>,
    },
    /// Hex dump of bytes at an address (hex RVA or virtual address).
    Dump {
        address: String,
        /// How many bytes.
        #[arg(default_value_t = 64)]
        len: usize,
        /// Bytes per line, grouped by this many bytes.
        #[arg(long, default_value_t = 16)]
        width: usize,
    },
    /// C-like pseudocode for the function containing an address (hex RVA or virtual address).
    Decompile {
        address: String,
        /// Also decompile the functions it calls, this many levels deep.
        #[arg(long, default_value_t = 0)]
        depth: usize,
    },
    /// Write every function as source-like files with an index (never commit the output).
    ExportSource {
        /// Where to write the tree.
        #[arg(long, default_value = "Output/decomp/src")]
        out: PathBuf,
        /// Functions decompiled at once.
        #[arg(long, default_value_t = 4)]
        jobs: usize,
        /// Leave files that an earlier run finished as they are.
        #[arg(long)]
        resume: bool,
        /// Only the files holding these: an address (0x...), a function or class name, or part of a file path.
        #[arg(long, value_delimiter = ',')]
        only: Vec<String>,
        /// Functions larger than this many bytes are left as stubs.
        #[arg(long, default_value_t = 0x2_0000)]
        max_size: u32,
        /// The program database to take names, classes and source files from. Built and saved there when missing.
        /// Defaults to program.db next to the output folder.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Name functions from the executable's own tables only, without the program database.
        #[arg(long)]
        no_db: bool,
        /// Functions per file for code with no known source file or class.
        #[arg(long, default_value_t = 200)]
        per_file: usize,
    },
    /// Code that calls, jumps to or references an address, an import or a string.
    Xrefs {
        /// A hex RVA or virtual address.
        address: Option<String>,
        /// An imported function's name, e.g. CreateFileW.
        #[arg(long)]
        import: Option<String>,
        /// Text of a string in the data sections.
        #[arg(long)]
        string: Option<String>,
        /// Most references to print.
        #[arg(long, default_value_t = 100)]
        limit: usize,
    },
    /// Build the whole-program database (functions, call graph, RTTI classes, evidence-based names) and save it.
    Analyze {
        /// Where to write the database.
        #[arg(long, default_value = "Output/decomp/program.db")]
        out: PathBuf,
        /// Worker threads for the scan.
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Look at every executable image in the game folder (the executable and all DLLs) for signs of malware, without
    /// running or loading anything: entropy, risky imports, strings, overlay and Authenticode hash checks.
    Triage {
        /// Folder with the Windows copies of the runtime libraries to compare with. Defaults to System32.
        #[arg(long)]
        system: Option<PathBuf>,
        /// Folders to search for other copies of each library, to find the signed original of a file whose
        /// signature does not match. May be given more than once; defaults to Program Files and WinSxS.
        #[arg(long)]
        search: Vec<PathBuf>,
    },
    /// Readable text in the executable's data sections.
    Strings {
        /// Only strings containing this text.
        #[arg(long)]
        find: Option<String>,
        /// Shortest string to report.
        #[arg(long, default_value_t = 8)]
        min: usize,
        /// Most strings to print.
        #[arg(long, default_value_t = 200)]
        limit: usize,
    },
}

#[derive(Debug, Args)]
pub struct ShadersArgs {
    #[command(subcommand)]
    pub command: ShadersCommand,
}

#[derive(Debug, Subcommand)]
pub enum ShadersCommand {
    /// Read every shader container in shaders.rpf and report what it holds. Writes nothing.
    Scan(ScanArgs),
    /// Print one shader's GPU instructions.
    Disasm(DisasmArgs),
    /// Check how much of every shader the translator handles, and list what it can't yet. Writes nothing.
    Report(ReportArgs),
    /// Measure which user SGPRs each vertex, pixel, geometry, mesh and compute program reads first and how it
    /// uses them. Reads only; --json also writes the result under the output folder.
    Census(CensusArgs),
    /// Translate every shader and have the graphics driver build it into a pipeline. Writes nothing.
    Verify(VerifyArgs),
    /// Translate shaders to SPIR-V on the CPU only (no GPU, no pipelines) and count the failures by kind.
    Translate(TranslateArgs),
}

#[derive(Debug, Args)]
pub struct TranslateArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Stop after this many shader containers.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Translate every Nth container.
    #[arg(long, default_value_t = 1)]
    pub every: usize,
    /// Only containers of this stage: ps, vs, gs, ms or cs.
    #[arg(long)]
    pub stage: Option<String>,
    /// Only containers whose name contains this text.
    #[arg(long)]
    pub name: Option<String>,
    /// Write each translated program into this folder, at most --save-max of them.
    #[arg(long)]
    pub save_spirv: Option<PathBuf>,
    /// Most programs --save-spirv writes.
    #[arg(long, default_value_t = 100)]
    pub save_max: usize,
    /// Print the name of every failing container.
    #[arg(long)]
    pub each: bool,
    /// How many containers are translated at once.
    #[arg(long, default_value_t = 1)]
    pub jobs: usize,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Stop after this many shader containers.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Only containers of this stage: ps, vs, gs, ms or cs.
    #[arg(long)]
    pub stage: Option<String>,
    /// Only containers whose name contains this text.
    #[arg(long)]
    pub name: Option<String>,
    /// Work on every Nth container of those selected.
    #[arg(long, default_value_t = 1)]
    pub every: usize,
    /// Write each translated program into this folder.
    #[arg(long)]
    pub save_spirv: Option<PathBuf>,
    /// Build this SPIR-V file in place of each translated program.
    #[arg(long)]
    pub use_spirv: Option<PathBuf>,
    /// Only translate; build no pipelines.
    #[arg(long)]
    pub no_build: bool,
    /// Print each shader with its size and how long the driver took.
    #[arg(long)]
    pub each: bool,
    /// How many shaders the driver builds at once. Each large shader can take several gigabytes to build.
    #[arg(long, default_value_t = 1)]
    pub jobs: usize,
}

#[derive(Debug, Args)]
pub struct ReportArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// How many missing instructions to list.
    #[arg(long, default_value_t = 40)]
    pub top: usize,
    /// Also print one example of each missing instruction.
    #[arg(long)]
    pub examples: bool,
    /// Only count lane patterns of 64-lane programs: skips lifting and building, which is much faster.
    #[arg(long)]
    pub lanes_only: bool,
}

#[derive(Debug, Args)]
pub struct DisasmArgs {
    /// The shader's name, as shown by the scan or the shader report.
    pub name: String,
    /// Which of the containers with this name, counting from 1.
    #[arg(long, default_value_t = 1)]
    pub nth: usize,
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct CensusArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
    /// Only containers of these stages: ps, vs, gs, ms or cs. May be given more than once.
    #[arg(long)]
    pub stage: Vec<String>,
    /// Stop after this many shader containers.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Read every Nth container.
    #[arg(long, default_value_t = 1)]
    pub every: usize,
    /// Also write the whole census, per program too, as census.json under --output.
    #[arg(long)]
    pub json: bool,
    /// Where census.json goes.
    #[arg(long, default_value = "Output")]
    pub output: PathBuf,
}

#[derive(Debug, Args)]
pub struct ScanArgs {
    /// The game folder. Searched for when omitted.
    #[arg(long)]
    pub game: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    /// The folder the settings files are in. Missing files are written with their defaults.
    #[arg(long, global = true, default_value = "Config")]
    pub dir: PathBuf,
    #[command(subcommand)]
    pub command: Option<ConfigCommand>,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print every setting in use (the default command).
    Show,
    /// Say whether DLSS can run on this PC and, when it cannot, why not.
    Dlss,
    /// Replace settings files with their documented defaults.
    Reset {
        /// Only these files, such as graphics or input.toml. All of them when omitted.
        file: Vec<String>,
    },
}

#[derive(Debug, Args)]
pub struct SystemsArgs {
    #[command(subcommand)]
    pub command: SystemsCommand,
}

#[derive(Debug, Subcommand)]
pub enum SystemsCommand {
    /// Convert one loose game file to readable text: RBF0 to XML, a string table to JSON, plain XML as it is.
    Export {
        input: PathBuf,
        /// A file to write, or a folder to write the file into under its Systems/ path.
        output: PathBuf,
    },
    /// Convert readable text back: RBF0 XML to binary, or a text JSON patched into the resource it came from.
    Import {
        input: PathBuf,
        output: PathBuf,
        /// For a text JSON: the original string-table resource to patch.
        #[arg(long)]
        base: Option<PathBuf>,
    },
    /// Show which Systems/ folder each kind of file goes to and which systems are not decoded yet.
    Map,
    /// Write a NOT_DECODED.md note for every system whose format is not decoded, under this folder.
    Notes { folder: PathBuf },
}
