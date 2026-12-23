use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

const REMEMBERED: usize = 1024;

type Handled = Arc<tokio::sync::Mutex<bool>>;

#[derive(Default)]
pub(crate) struct Timers(Mutex<(HashMap<String, Handled>, VecDeque<String>)>);

impl Timers {
    /// Locked while a delivery of the timer is handled; `true` once one has succeeded.
    pub fn handled(&self, timer_id: &str) -> Handled {
        let mut timers = self.0.lock().expect("handled timers");
        let (handled, order) = &mut *timers;
        if let Some(timer) = handled.get(timer_id) {
            return timer.clone();
        }
        if order.len() == REMEMBERED
            && let Some(oldest) = order.pop_front()
        {
            handled.remove(&oldest);
        }
        order.push_back(timer_id.to_owned());
        handled.entry(timer_id.to_owned()).or_default().clone()
    }
}
