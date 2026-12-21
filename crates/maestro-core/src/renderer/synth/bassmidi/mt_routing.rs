use std::time::Duration;

const KEYS: usize = 16 * 128;
const SLOTS: usize = 1024;
// odd, so a lap visits every slot once and scatters each stream's run of slots
const STRIDE: usize = 389;

pub(super) struct Router {
    dispatch: Box<[u8; SLOTS]>,
    cursor: usize,

    stream: Box<[u8; KEYS]>,
    held: Box<[u16; KEYS]>,

    last: [u8; 16],
    portamento: [bool; 16],
}

impl Router {
    pub fn new(streams: usize) -> Self {
        let mut router = Self {
            dispatch: Box::new([0; SLOTS]),
            cursor: 0,
            stream: Box::new([0; KEYS]),
            held: Box::new([0; KEYS]),
            last: [0; 16],
            portamento: [false; 16],
        };
        router.plan(std::iter::repeat_n(Duration::ZERO, streams));
        router
    }

    pub fn plan(&mut self, costs: impl Iterator<Item = Duration> + Clone) {
        let costs = costs.map(|c| c.as_nanos() as u64);
        let ceiling = 2 * costs.clone().sum::<u64>() / costs.clone().count().max(1) as u64;
        let weight = |cost: u64| ceiling.saturating_sub(cost) + 1;
        let total = costs.clone().map(weight).sum::<u64>();

        // streams under the average render time get a bigger share of the next block's notes
        // the ones at twice the average or more get none
        let (mut acc, mut start) = (0, 0);
        for (stream, cost) in costs.enumerate() {
            acc += weight(cost);
            let end = (acc * SLOTS as u64 / total) as usize;
            self.dispatch[start..end].fill(stream as u8);
            start = end;
        }
    }

    pub fn note_on(&mut self, channel: u8, key: u8) -> usize {
        let (k, ch) = (index(channel, key), channel as usize);

        if self.held[k] == 0 {
            self.stream[k] = match self.portamento[ch] {
                true => self.last[ch],
                false => self.next_slot(),
            };
        }

        if !self.portamento[ch] {
            self.last[ch] = self.stream[k];
        }

        self.held[k] = self.held[k].saturating_add(1);
        self.stream[k] as usize
    }

    fn next_slot(&mut self) -> u8 {
        let stream = self.dispatch[self.cursor];
        self.cursor = (self.cursor + STRIDE) % SLOTS;
        stream
    }

    pub fn note_off(&mut self, channel: u8, key: u8, oldest_only: bool) -> Option<usize> {
        let k = index(channel, key);
        if self.held[k] == 0 {
            return None;
        }

        self.held[k] = if oldest_only { self.held[k] - 1 } else { 0 };

        Some(self.stream[k] as usize)
    }

    pub fn control_change(&mut self, channel: u8, param: u8, val: u8) {
        match param {
            65 => self.portamento[channel as usize] = val >= 64,
            // reset all controllers turns portamento off
            121 => self.portamento[channel as usize] = false,
            // all sound off / all notes off
            120 | 123 => self.held[index(channel, 0)..][..128].fill(0),
            _ => {}
        }
    }

    // GM on/off/GM2 on, GS reset and XG system on turn portamento off
    pub fn system_exclusive(&mut self, data: &[u8]) {
        if let [0x7E, _, 0x09, ..]
        | [0x41, _, 0x42, 0x12, 0x40, 0x00, 0x7F, ..]
        | [0x43, _, 0x4C, 0x00, 0x00, 0x7E, ..] = data
        {
            self.portamento = [false; 16];
        }
    }

    pub fn clear(&mut self) {
        self.held.fill(0);
        self.portamento = [false; 16];
    }
}

fn index(channel: u8, key: u8) -> usize {
    channel as usize * 128 + key as usize
}
