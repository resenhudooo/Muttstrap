//! First-start popups (ui/onboarding.slint): a welcome with Discord / GitHub on the very first start,
//! then, 10 seconds after it closes, a plain-words notice when FFlag Manager is also on this PC.
//! On later starts the FFM notice comes 10 seconds after start, until the user deals with it.
use crate::settings::{self, Settings};
use crate::{AppWindow, OnboardingState, SettingsBridge};
use slint::ComponentHandle;
use std::sync::Arc;
use std::time::Duration;

const WELCOME_DELAY: Duration = Duration::from_millis(900);
const FFM_NOTICE_DELAY: Duration = Duration::from_secs(10);
/// Every popup can only be closed after this many seconds (like FFM's).
const LOCK_SECONDS: i32 = 5;

fn ffm_notice_pending(store: &Settings) -> bool {
    !store.switch(settings::FFM_NOTICE_ACK) && crate::ffm_bridge::status(store).installed
}

pub fn is_pending(store: &Settings) -> bool {
    !store.switch(settings::WELCOME_SEEN) || ffm_notice_pending(store)
}

fn open_step(app: &AppWindow, step: i32) {
    let o = app.global::<OnboardingState>();
    if o.get_step() != 0 {
        return;
    }
    o.set_seconds_left(LOCK_SECONDS);
    o.set_step(step);
}

fn schedule_ffm_notice(app: &AppWindow, store: &Arc<Settings>) {
    let (weak, store) = (app.as_weak(), store.clone());
    slint::Timer::single_shot(FFM_NOTICE_DELAY, move || {
        let Some(app) = weak.upgrade() else { return };
        if !ffm_notice_pending(&store) {
            return;
        }
        app.global::<OnboardingState>().set_ffm_running(crate::ffm_bridge::status(&store).running);
        open_step(&app, 2);
    });
}

pub fn wire(app: &AppWindow, store: &Arc<Settings>) {
    // Dev aid: MUTTSTRAP_DEV_ONBOARDING=1|2 shows that popup at once (for snapshots).
    if let Some(step) = std::env::var("MUTTSTRAP_DEV_ONBOARDING").ok().and_then(|s| s.parse::<i32>().ok()) {
        open_step(app, step);
        return;
    }
    if cfg!(test) || std::env::var_os("MUTTSTRAP_DEV_SNAPSHOT").is_some() {
        return;
    }
    let o = app.global::<OnboardingState>();
    {
        let (weak, store) = (app.as_weak(), store.clone());
        o.on_closed(move |step| {
            let Some(app) = weak.upgrade() else { return };
            app.global::<OnboardingState>().set_step(0);
            if step == 1 {
                store.set(settings::WELCOME_SEEN.0, serde_json::Value::Bool(true));
                let _ = store.save();
                schedule_ffm_notice(&app, &store);
            }
            if (step == 1 && !ffm_notice_pending(&store)) || step == 2 {
                let (weak_c, store_c) = (app.as_weak(), store.clone());
                slint::Timer::single_shot(Duration::from_millis(350), move || {
                    if let Some(a) = weak_c.upgrade() {
                        let _ = crate::ffm_bridge::maybe_prompt_conflict(&a, &store_c, "Startup");
                    }
                });
            }
        });
    }
    {
        let weak = app.as_weak();
        o.on_dont_remind(move || {
            if let Some(app) = weak.upgrade() {
                // same path as the FFM card's "Got it": saves the flag and clears the red ping/halo
                app.global::<SettingsBridge>().invoke_ack_ffm_notice();
            }
        });
    }
    if store.switch(settings::WELCOME_SEEN) {
        schedule_ffm_notice(app, store);
    } else {
        let weak = app.as_weak();
        slint::Timer::single_shot(WELCOME_DELAY, move || {
            if let Some(app) = weak.upgrade() {
                open_step(&app, 1);
            }
        });
    }
}
