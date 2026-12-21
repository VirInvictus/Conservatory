//! The browse cover column's size-aware texture cache. Cache misses decode
//! in short idle slices so row binding only looks up a texture.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque, hash_map::Entry};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gtk::{gdk, gdk_pixbuf, glib};
use gtk4 as gtk;

/// Keep recently seen albums warm without retaining every cover browsed.
const MAX_TEXTURES: usize = 256;
const IDLE_BUDGET: Duration = Duration::from_millis(8);
type CoverKey = (PathBuf, i32);

/// The requester checks that its cell still shows the same cover before paint.
pub type CoverRepaint = Rc<dyn Fn(&Path, Option<gdk::Texture>)>;

#[derive(Clone, Default)]
pub struct CoverCache {
    state: Rc<RefCell<CacheState>>,
}

struct CachedCover {
    texture: gdk::Texture,
    last_used: u64,
}

#[derive(Default)]
struct CacheState {
    textures: HashMap<CoverKey, CachedCover>,
    access: u64,
    order: VecDeque<CoverKey>,
    pending: HashMap<CoverKey, Vec<CoverRepaint>>,
    draining: bool,
}

impl CacheState {
    fn texture(&mut self, key: &CoverKey) -> Option<gdk::Texture> {
        let cover = self.textures.get_mut(key)?;
        self.access += 1;
        cover.last_used = self.access;
        Some(cover.texture.clone())
    }

    fn insert(&mut self, key: CoverKey, texture: gdk::Texture) {
        self.access += 1;
        self.textures.insert(
            key,
            CachedCover {
                texture,
                last_used: self.access,
            },
        );
        if self.textures.len() > MAX_TEXTURES {
            let least_recent = self
                .textures
                .iter()
                .min_by_key(|(_, cover)| cover.last_used)
                .map(|(key, _)| key.clone())
                .expect("cache exceeds capacity");
            self.textures.remove(&least_recent);
        }
    }

    fn enqueue(&mut self, key: CoverKey, repaint: CoverRepaint) {
        match self.pending.entry(key) {
            Entry::Occupied(mut queued) => queued.get_mut().push(repaint),
            Entry::Vacant(queued) => {
                self.order.push_back(queued.key().clone());
                queued.insert(vec![repaint]);
            }
        }
    }

    fn take_next(&mut self) -> Option<(CoverKey, Vec<CoverRepaint>)> {
        let key = self.order.pop_front()?;
        let repaints = self.pending.remove(&key).expect("decode queued by key");
        Some((key, repaints))
    }
}

impl CoverCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Look up a cover already decoded at the requested size.
    pub fn texture(&self, path: &Path, size: i32) -> Option<gdk::Texture> {
        self.state.borrow_mut().texture(&(path.to_path_buf(), size))
    }

    /// Queue a decode and notify every cell waiting for this path and size.
    pub fn request(&self, path: PathBuf, size: i32, repaint: CoverRepaint) {
        let key = (path, size);
        let mut state = self.state.borrow_mut();
        if let Some(texture) = state.texture(&key) {
            drop(state);
            repaint(&key.0, Some(texture));
            return;
        }
        state.enqueue(key, repaint);
        if state.draining {
            return;
        }
        state.draining = true;

        let weak = Rc::downgrade(&self.state);
        glib::idle_add_local(move || {
            let Some(state) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            Self { state }.drain_slice()
        });
    }

    fn drain_slice(&self) -> glib::ControlFlow {
        let start = Instant::now();
        loop {
            let next = self.state.borrow_mut().take_next();
            let Some((key, repaints)) = next else {
                self.state.borrow_mut().draining = false;
                return glib::ControlFlow::Break;
            };
            let texture = gdk_pixbuf::Pixbuf::from_file_at_scale(&key.0, key.1, key.1, true)
                .ok()
                .map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf));
            if let Some(texture) = &texture {
                self.state.borrow_mut().insert(key.clone(), texture.clone());
            }
            for repaint in repaints {
                repaint(&key.0, texture.clone());
            }
            if start.elapsed() >= IDLE_BUDGET {
                return glib::ControlFlow::Continue;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::TextureExt;

    #[test]
    fn pending_decodes_coalesce_only_the_same_path_and_size() {
        let mut state = CacheState::default();
        let small = (PathBuf::from("cover.jpg"), 32);
        let large = (small.0.clone(), 64);
        let repaint: CoverRepaint = Rc::new(|_, _| {});
        state.enqueue(small.clone(), repaint.clone());
        state.enqueue(large.clone(), repaint.clone());
        state.enqueue(small.clone(), repaint);

        let (key, repaints) = state.take_next().unwrap();
        assert_eq!(key, small);
        assert_eq!(repaints.len(), 2);
        let (key, repaints) = state.take_next().unwrap();
        assert_eq!(key, large);
        assert_eq!(repaints.len(), 1);
        assert!(state.take_next().is_none());
    }

    #[test]
    #[ignore = "requires a graphical display"]
    fn texture_misses_decode_in_idle_and_evict_the_least_recently_used() {
        gtk::init().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cover.png");
        let pixbuf =
            gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, false, 8, 96, 96).unwrap();
        pixbuf.fill(0x785634ff);
        pixbuf.savev(&path, "png", &[]).unwrap();
        let cache = CoverCache::new();

        assert!(cache.texture(&path, 16).is_none());
        let sizes = Rc::new(RefCell::new(Vec::new()));
        for size in [16, 32, 16] {
            let sizes = sizes.clone();
            cache.request(
                path.clone(),
                size,
                Rc::new(move |_, texture| sizes.borrow_mut().push(texture.unwrap().width())),
            );
        }
        assert!(sizes.borrow().is_empty());
        while cache.drain_slice() == glib::ControlFlow::Continue {}
        assert_eq!(*sizes.borrow(), [16, 16, 32]);
        let small = cache.texture(&path, 16).unwrap();
        let mut state = cache.state.borrow_mut();
        for n in 0..MAX_TEXTURES - 2 {
            state.insert((PathBuf::from(n.to_string()), 16), small.clone());
        }
        assert!(state.texture(&(path.clone(), 16)).is_some());
        state.insert((PathBuf::from("next"), 16), small);

        assert_eq!(state.textures.len(), MAX_TEXTURES);
        assert!(state.texture(&(path.clone(), 32)).is_none());
        assert!(state.texture(&(path, 16)).is_some());
    }
}
