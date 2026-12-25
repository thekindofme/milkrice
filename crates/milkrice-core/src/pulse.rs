//! The Linux sound server, through the PulseAudio client library. PipeWire answers the same
//! protocol, so this one path covers both.
//!
//! Every request has a deadline, so a hung sound server can't hang Milkrice.
use anyhow::{bail, Context as _, Result};
use libpulse_binding as pa;
use pa::callbacks::ListResult;
use pa::context::{Context, FlagSet, State};
use pa::mainloop::standard::Mainloop;
use pa::proplist::{properties, Proplist};
use pa::time::MicroSeconds;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

const DEADLINE: Duration = Duration::from_secs(3);

/// A connection to the sound server, driven by the thread that owns it.
pub struct Server {
    // Declared before the main loop so it is released first.
    pub context: Context,
    mainloop: Mainloop,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.context.disconnect();
    }
}

impl Server {
    /// `start` lets the client library launch PulseAudio when it isn't running. Only recording
    /// needs that; a background check must not bring back a server the user stopped.
    pub fn connect(start: bool) -> Result<Self> {
        let mut props = Proplist::new().context("creating a property list")?;
        for (k, v) in [
            (properties::APPLICATION_NAME, "Milkrice"),
            (properties::APPLICATION_ID, "com.yasithfernando.milkrice"),
            (properties::APPLICATION_ICON_NAME, "milkrice"),
        ] {
            // Labels for the system's volume settings; recording works without them.
            let _ = props.set_str(k, v);
        }
        let mainloop = Mainloop::new().context("creating the sound server loop")?;
        let mut context = Context::new_with_proplist(&mainloop, "Milkrice", &props).context("creating the sound server connection")?;
        context.connect(None, if start { FlagSet::NOFLAGS } else { FlagSet::NOAUTOSPAWN }, None).context("can't reach the sound server")?;
        let mut server = Self { context, mainloop };
        let deadline = Instant::now() + DEADLINE;
        while server.context.get_state() != State::Ready {
            server.step(Duration::from_millis(50))?;
            if Instant::now() > deadline {
                bail!("the sound server didn't answer");
            }
        }
        Ok(server)
    }

    /// Handle whatever the server sent, waiting at most `wait` for something to arrive.
    pub fn step(&mut self, wait: Duration) -> Result<()> {
        self.mainloop.prepare(Some(MicroSeconds(wait.as_micros() as u64))).context("sound server loop")?;
        self.mainloop.poll().context("sound server loop")?;
        self.mainloop.dispatch().context("sound server loop")?;
        if matches!(self.context.get_state(), State::Failed | State::Terminated) {
            bail!("no connection to the sound server (PipeWire or PulseAudio)");
        }
        Ok(())
    }

    fn wait(&mut self, done: impl Fn() -> bool) -> Result<()> {
        let deadline = Instant::now() + DEADLINE;
        while !done() {
            self.step(Duration::from_millis(50))?;
            if Instant::now() > deadline {
                bail!("the sound server didn't answer");
            }
        }
        Ok(())
    }

    /// Devices and the names of the default ones.
    pub fn devices(&mut self) -> Result<Devices> {
        let intro = self.context.introspect();
        let defaults = Rc::new(RefCell::new(None));
        let sinks = Listing::new();
        let sources = Listing::new();
        let d = defaults.clone();
        let _info = intro.get_server_info(move |i| *d.borrow_mut() = Some((owned(&i.default_source_name), owned(&i.default_sink_name))));
        let list = sinks.clone();
        let _sinks = intro.get_sink_info_list(move |r| {
            list.add(r, |s| Some(Output { name: owned(&s.name)?, label: owned(&s.description), monitor: owned(&s.monitor_source_name)? }))
        });
        let list = sources.clone();
        let _sources = intro.get_source_info_list(move |r| {
            list.add(r, |s| {
                // A monitor is what an output is playing, not a microphone.
                if s.monitor_of_sink.is_some() {
                    return None;
                }
                let name = owned(&s.name)?;
                Some(Input { label: owned(&s.description).unwrap_or_else(|| name.clone()), name })
            })
        });
        self.wait(|| defaults.borrow().is_some() && sinks.done() && sources.done())?;
        let (default_input, default_output) = defaults.take().unwrap_or_default();
        Ok(Devices { default_input, default_output, inputs: distinct(sources.take()?), outputs: sinks.take()? })
    }

    /// Who is using sound right now.
    pub fn streams(&mut self) -> Result<Streams> {
        let intro = self.context.introspect();
        let monitors = Listing::new();
        let recording = Listing::new();
        let playing = Listing::new();
        let list = monitors.clone();
        let _monitors = intro.get_source_info_list(move |r| list.add(r, |s| s.monitor_of_sink.map(|_| s.index)));
        let list = recording.clone();
        let _recording = intro.get_source_output_info_list(move |r| {
            list.add(r, |o| {
                // Volume panels draw their level meters from "peaks" streams; nobody is talking.
                let meter = o.resample_method.as_deref() == Some("peaks");
                (!o.corked && !meter).then(|| (o.source, app_ids(&o.proplist)))
            })
        });
        let list = playing.clone();
        let _playing = intro.get_sink_input_info_list(move |r| list.add(r, |i| (!i.corked).then_some(())));
        self.wait(|| monitors.done() && recording.done() && playing.done())?;
        let monitors = monitors.take()?;
        Ok(Streams {
            mic_users: recording.take()?.into_iter().filter(|(source, _)| !monitors.contains(source)).map(|(_, ids)| ids).collect(),
            playing: !playing.take()?.is_empty(),
        })
    }
}

pub struct Input {
    /// What the server calls it, e.g. `alsa_input.usb-Shure_MV7-00.mono-fallback`.
    pub name: String,
    /// What people call it, e.g. "Shure MV7 Mono". Unique among the inputs.
    pub label: String,
}

pub struct Output {
    pub name: String,
    pub label: Option<String>,
    /// The source that hears everything this output plays.
    pub monitor: String,
}

pub struct Devices {
    default_input: Option<String>,
    default_output: Option<String>,
    pub inputs: Vec<Input>,
    pub outputs: Vec<Output>,
}

impl Devices {
    /// None without a microphone (the server then offers a monitor as its default source).
    pub fn default_input(&self) -> Option<&Input> {
        self.inputs.iter().find(|i| Some(&i.name) == self.default_input.as_ref())
    }

    pub fn default_output(&self) -> Option<&Output> {
        self.outputs.iter().find(|o| Some(&o.name) == self.default_output.as_ref())
    }
}

pub struct Streams {
    /// Names each app recording from a microphone goes by (Milkrice's own streams included).
    pub mic_users: Vec<Vec<String>>,
    /// Something is playing.
    pub playing: bool,
}

/// Collects the answers of a list request.
struct Listing<T> {
    items: RefCell<Vec<T>>,
    /// How the list ended, once it has.
    end: Cell<Option<ListEnd>>,
}

#[derive(Clone, Copy, PartialEq)]
enum ListEnd {
    Complete,
    Failed,
}

impl<T> Listing<T> {
    fn new() -> Rc<Self> {
        Rc::new(Self { items: RefCell::default(), end: Cell::new(None) })
    }

    fn add<I>(&self, answer: ListResult<&I>, pick: impl FnOnce(&I) -> Option<T>) {
        match answer {
            ListResult::Item(i) => self.items.borrow_mut().extend(pick(i)),
            ListResult::End => self.end.set(Some(ListEnd::Complete)),
            ListResult::Error => self.end.set(Some(ListEnd::Failed)),
        }
    }

    fn done(&self) -> bool {
        self.end.get().is_some()
    }

    /// A list that broke off is an error: read as "nothing there", it would end a recording.
    fn take(&self) -> Result<Vec<T>> {
        anyhow::ensure!(self.end.get() == Some(ListEnd::Complete), "the sound server couldn't list its devices");
        Ok(self.items.take())
    }
}

fn owned(s: &Option<std::borrow::Cow<str>>) -> Option<String> {
    s.as_deref().filter(|s| !s.is_empty()).map(str::to_string)
}

fn app_ids(p: &Proplist) -> Vec<String> {
    [properties::APPLICATION_PROCESS_BINARY, properties::APPLICATION_ID, "pipewire.access.portal.app_id", properties::APPLICATION_NAME]
        .into_iter()
        .filter_map(|k| p.get_str(k))
        .collect()
}

/// Microphones are chosen and remembered by label, so two identical headsets need telling apart.
fn distinct(mut inputs: Vec<Input>) -> Vec<Input> {
    let labels: Vec<String> = inputs.iter().map(|i| i.label.clone()).collect();
    for i in inputs.iter_mut() {
        if labels.iter().filter(|l| **l == i.label).count() > 1 {
            i.label = format!("{} ({})", i.label, i.name);
        }
    }
    inputs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_microphones_get_distinct_labels() {
        let input = |name: &str, label: &str| Input { name: name.into(), label: label.into() };
        let out = distinct(vec![input("usb-1", "Headset"), input("usb-2", "Headset"), input("pci", "Built-in")]);
        let labels: Vec<&str> = out.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, ["Headset (usb-1)", "Headset (usb-2)", "Built-in"]);
    }

    #[test]
    fn a_list_that_breaks_off_is_an_error_not_a_short_list() {
        let list = Listing::new();
        list.add(ListResult::Item(&1), |i| Some(*i));
        list.add(ListResult::End, |i: &i32| Some(*i));
        assert_eq!(list.take().unwrap(), [1]);
        let broken = Listing::new();
        broken.add(ListResult::Item(&1), |i| Some(*i));
        broken.add(ListResult::Error, |i: &i32| Some(*i));
        assert!(broken.done() && broken.take().is_err());
    }

    #[test]
    fn a_monitor_is_never_the_default_microphone() {
        let d = Devices {
            default_input: Some("speakers.monitor".into()),
            default_output: Some("speakers".into()),
            inputs: vec![],
            outputs: vec![Output { name: "speakers".into(), label: None, monitor: "speakers.monitor".into() }],
        };
        assert!(d.default_input().is_none());
        assert_eq!(d.default_output().unwrap().monitor, "speakers.monitor");
    }
}
