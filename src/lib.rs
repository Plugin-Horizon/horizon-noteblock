//! NoteBlockMusicPlayer 1.10.0 with NoteBlockAPI 1.7.0 as an arismoko native mod (trait mod on `mod_api`). The logic
//! is the unchanged `horizon-noteblock-core` crate (library `horizon_noteblock`); this file only wires it to hooks and
//! host methods.
//!
//! - `server_about_to_start`: reads `plugins/NoteBlockMusicPlayer/` (relative to the server folder, as the Java plugin
//!   does) for the level named in `server.properties`.
//! - `server_tick` (start of a tick): hands the players in, sends the note sounds and action bar lines it answers with.
//! - `register_commands` / `run_mod_command`: one usage per root (`radio`, `wr`, `sr`, `pr`, `nbmp`, ...) taking the
//!   rest of the line; the line goes through the core's command table with the permission check of the original.

pub mod horizon_noteblock;
use crate::horizon_noteblock::commands;
use crate::horizon_noteblock::engine::{Engine, Out, PlayerView, WorldView};
use crate::horizon_noteblock::radio::MS_PER_SERVER_TICK;
use mod_api::{
    Command, CommandArgumentValue, CommandSource, Flow, Hooks, NodeDefault, PermissionGatherNodesEvent,
    PermissionLevel, PermissionNode, PermissionValueType, RegisterCommandsEvent, RunModCommandEvent,
    ServerAboutToStartEvent, ServerHost, ServerTickEvent, ServerTickPhase, SoundSource, Suggestion, TabCompleteEvent, Text,
};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The plugin folder, relative to the server folder (the game's working directory).
const FOLDER: &str = "plugins/NoteBlockMusicPlayer";

struct Loaded {
    /// The level's folder name, which the radios' worlds are compared with.
    level: String,
    engine: Engine,
    /// When the radios last ran: the song clock counts the real time between two ticks.
    last_tick: Option<Instant>,
}

#[derive(Default)]
struct Mod {
    loaded: Mutex<Option<Loaded>>,
}

fn log(line: &str) {
    eprintln!("[noteblock] {line}");
}

fn seed() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1)
}

/// `level-name` of `server.properties`, `world` when it is unset (Paper's default).
fn level_name() -> String {
    std::fs::read_to_string("server.properties")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("level-name="))
                .map(|name| name.trim().to_owned())
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "world".to_owned())
}

/// The first word of every usage (`radio`, `wr`, `nbmp`, ...), each once.
/// Roots this mod leaves to another: `/sr` is SkinsRestorer's on a network (the proxy and every lobby
/// carry it, and on Paper the proxy's `/sr` answers first); `/serverradio` stays for the server radio.
const GIVEN_AWAY: [&str; 1] = ["sr"];

/// Whether `/sr` is this mod's too: `register_sr = true` in `config/noteblock.toml` (a plain `key = value` line).
/// Off by default, because the SkinsRestorer port answers `/sr` on a network.
fn register_sr() -> bool {
    std::fs::read_to_string("config/noteblock.toml")
        .map(|text| {
            text.lines().any(|line| {
                let line = line.split('#').next().unwrap_or("").replace(' ', "");
                line == "register_sr=true"
            })
        })
        .unwrap_or(false)
}

fn roots() -> Vec<String> {
    let sr = register_sr();
    let mut roots: Vec<String> = commands::usages()
        .into_iter()
        .filter_map(|usage| usage.usage.split_whitespace().next().map(str::to_owned))
        .filter(|root| sr || !GIVEN_AWAY.contains(&root.as_str()))
        .collect();
    roots.sort();
    roots.dedup();
    roots
}

/// Minecraft's colour code for `code`, if it names a colour.
fn colour(code: char) -> Option<&'static str> {
    Some(match code {
        '0' => "black",
        '1' => "dark_blue",
        '2' => "dark_green",
        '3' => "dark_aqua",
        '4' => "dark_red",
        '5' => "dark_purple",
        '6' => "gold",
        '7' => "gray",
        '8' => "dark_gray",
        '9' => "blue",
        'a' => "green",
        'b' => "aqua",
        'c' => "red",
        'd' => "light_purple",
        'e' => "yellow",
        'f' => "white",
        _ => return None,
    })
}

/// The colour and style a run of text has.
#[derive(Clone, Copy, Default)]
struct Run {
    color: Option<&'static str>,
    bold: bool,
    italic: bool,
    underlined: bool,
    strike: bool,
    obfuscated: bool,
}

impl Run {
    fn piece(self, text: &str) -> Text {
        let mut piece = Text::literal(text);
        piece.style.color = self.color.map(str::to_owned);
        piece.style.bold = self.bold.then_some(true);
        piece.style.italic = self.italic.then_some(true);
        piece.style.underlined = self.underlined.then_some(true);
        piece.style.strikethrough = self.strike.then_some(true);
        piece.style.obfuscated = self.obfuscated.then_some(true);
        piece
    }
}

/// A line with `§` codes as a component tree. A colour code clears the styles before it, as Minecraft does.
fn styled(line: &str) -> Text {
    let mut root = Text::literal("");
    let mut run = Run::default();
    let mut text = String::new();
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c != '§' {
            text.push(c);
            continue;
        }
        let Some(code) = chars.next() else { break };
        if !text.is_empty() {
            root = root.append(run.piece(&text));
            text.clear();
        }
        run = match code.to_ascii_lowercase() {
            'r' => Run::default(),
            'l' => Run { bold: true, ..run },
            'o' => Run { italic: true, ..run },
            'n' => Run { underlined: true, ..run },
            'm' => Run { strike: true, ..run },
            'k' => Run { obfuscated: true, ..run },
            other => match colour(other) {
                Some(name) => Run { color: Some(name), ..Run::default() },
                None => run,
            },
        };
    }
    if !text.is_empty() {
        root = root.append(run.piece(&text));
    }
    root
}

/// Every permission node a usage names, once, with the operator level its usage falls back to (the first usage
/// that names it decides; the usages agree per node).
fn permission_nodes() -> std::collections::BTreeMap<String, u8> {
    let mut nodes = std::collections::BTreeMap::new();
    for usage in commands::usages() {
        if let Some(node) = usage.permission {
            nodes.entry(node).or_insert(usage.level);
        }
    }
    nodes
}

#[mod_api::horizon_mod]
impl Hooks for Mod {
    fn permission_gather_nodes(&self, event: &mut PermissionGatherNodesEvent<'_>) {
        for (node, level) in permission_nodes() {
            let _ = event.nodes.add(
                PermissionNode::new(node, PermissionValueType::Boolean),
                NodeDefault::Level(PermissionLevel::from_level(i32::from(level))),
            );
        }
    }

    fn server_about_to_start(&self, _: &mut dyn ServerHost, _: &mut ServerAboutToStartEvent) {
        let level = level_name();
        // Bukkit's three world names of the level: a world radio may name the nether or the end.
        let worlds = vec![level.clone(), format!("{level}_nether"), format!("{level}_the_end")];
        let mut engine = Engine::load(Path::new(FOLDER), worlds, seed());
        for line in engine.take_log() {
            log(&line);
        }
        log(&format!("{FOLDER} read for level {level}"));
        *self.loaded.lock().unwrap_or_else(|e| e.into_inner()) = Some(Loaded { level, engine, last_tick: None });
    }

    fn register_commands(&self, _: &mut dyn ServerHost, event: &mut RegisterCommandsEvent<'_>) {
        // Every root takes the rest of the line; the original's usages and levels are checked in `run_mod_command`.
        // Tab completion of the sub-commands, radios, playlists and songs is `tab_complete` below.
        for root in roots() {
            event.commands.push(Command::new(&format!("{root} [args:text]")));
        }
    }

    fn run_mod_command(&self, host: &mut dyn ServerHost, event: &mut RunModCommandEvent<'_>) -> Flow {
        let words = &event.command.literals;
        let Some(root) = words.first() else {
            return Flow::Continue;
        };
        if !roots().contains(root) {
            return Flow::Continue;
        }
        let mut line = words.join(" ");
        if let Some(CommandArgumentValue::String(args)) = event.command.argument("args")
            && !args.is_empty()
        {
            line.push(' ');
            line.push_str(args);
        }
        // The console, RCON, command blocks and functions have every permission, as Bukkit's console does; the
        // player controls (`/radio toggle|volume`) need a player and answer nothing without one.
        let player = match &event.source {
            CommandSource::Player { player, .. } => Some(*player),
            _ => None,
        };
        let uuid = player.map(|p| p.uuid());
        // The original asks the node of the matched usage (`radio.toggle`, `nbmp.admin`, ...) with `hasPermission`.
        // Bukkit also grants a node to whoever has a parent that lists it in `childrens` (`commands::granting_nodes`).
        // The node's default (declared in `permission_gather_nodes`) decides unless the handler answers; any error
        // is a denial. The queries run before the engine lock, since they need the host.
        let granted = match (player, commands::needs(&line)) {
            (Some(player), Some((node, _))) => {
                let mut nodes = vec![node.clone()];
                nodes.extend(commands::granting_nodes(&node).into_iter().map(str::to_owned));
                nodes.iter().any(|name| {
                    player
                        .permission_bool(&mut *host, &PermissionNode::new(name.clone(), PermissionValueType::Boolean))
                        .unwrap_or(false)
                })
            }
            _ => true,
        };
        let answer = {
            let mut slot = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
            let Some(loaded) = slot.as_mut() else {
                return Flow::Continue;
            };
            let answer = loaded.engine.command_checked(uuid, &line, |_, _| granted);
            for log_line in loaded.engine.take_log() {
                log(&log_line);
            }
            answer
        };
        if !answer.ran {
            return Flow::Continue;
        }
        for reply in answer.lines {
            let _ = host.commands().feedback(styled(&reply));
        }
        Flow::Cancel
    }

    fn tab_complete(&self, host: &mut dyn ServerHost, event: &mut TabCompleteEvent<'_>) {
        let line = event.command.trim_start_matches('/');
        let Some(root) = line.split(' ').next() else { return };
        if !roots().iter().any(|r| r.eq_ignore_ascii_case(root)) {
            return;
        }
        let slot = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
        let Some(loaded) = slot.as_ref() else { return };
        let end = event.command.len();
        let start = event.command.rfind(' ').map_or(0, |i| i + 1);
        // Only what the player may run: the same LuckPerms query as `run_mod_command`; a player the host does not
        // know, or an error, is a denial.
        let player = host.player(event.player);
        let allowed = |node: &str| {
            player.is_some_and(|p| {
                p.permission_bool(&mut *host, &PermissionNode::new(node.to_owned(), PermissionValueType::Boolean))
                    .unwrap_or(false)
            })
        };
        for name in commands::complete_checked(&loaded.engine, line, allowed) {
            if !event.suggestions.iter().any(|s| s.text.eq_ignore_ascii_case(&name)) {
                event.suggestions.push(Suggestion::new((start, end), name));
            }
        }
    }

    fn server_tick(&self, host: &mut dyn ServerHost, event: &mut ServerTickEvent<'_>) {
        if !matches!(event.phase, ServerTickPhase::ServerTickStart { world_running: true, .. }) {
            return;
        }
        let players = host.players().server_players();
        let outs: Vec<Out> = {
            let mut slot = self.loaded.lock().unwrap_or_else(|e| e.into_inner());
            let Some(loaded) = slot.as_mut() else {
                return;
            };
            let view = WorldView {
                level: loaded.level.clone(),
                players: players
                    .iter()
                    .filter_map(|p| {
                        let dimension = p.level(&*host)?.dimension_id().to_owned();
                        let pos = p.entity().position(&*host)?;
                        Some(PlayerView { uuid: p.uuid(), dimension, pos })
                    })
                    .collect(),
            };
            // Real time since the last tick drives the song clock (the first tick counts one server tick).
            let now = Instant::now();
            let elapsed_ms = match loaded.last_tick {
                Some(last) => now.duration_since(last).as_secs_f32() * 1000.0,
                None => MS_PER_SERVER_TICK,
            };
            loaded.last_tick = Some(now);
            let outs = loaded.engine.tick_for(&view, elapsed_ms);
            for line in loaded.engine.take_log() {
                log(&line);
            }
            outs
        };
        for out in outs {
            match out {
                // NoteBlockAPI's MonoMode: the note is played where the listener stands, for them only.
                Out::Sound { uuid, sound, volume, pitch } => {
                    if let Some(p) = players.iter().find(|p| p.uuid() == uuid) {
                        p.play_sound(host, &sound, SoundSource::Master, volume, pitch);
                    }
                }
                Out::ActionBar { uuid, line } => {
                    if let Some(p) = players.iter().find(|p| p.uuid() == uuid) {
                        let _ = p.action_bar(host, styled(&line));
                    }
                }
            }
        }
    }
}
