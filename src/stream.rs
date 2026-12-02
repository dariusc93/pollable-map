pub mod set;
#[cfg(all(feature = "std", feature = "timeout"))]
pub mod timeout_map;
#[cfg(all(feature = "std", feature = "timeout"))]
pub mod timeout_set;

use crate::common::InnerMap;
use alloc::boxed::Box;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use futures::stream::{FusedStream, SelectAll};
use futures::{Stream, StreamExt};

/// Combining multiple streams into one, with each stream having a unique key.
pub struct StreamMap<K, S> {
    list: SelectAll<Pin<Box<InnerMap<K, S>>>>,
    terminate_on_empty: bool,
    closed: bool,
    waker: Option<Waker>,
}

impl<K, T> Default for StreamMap<K, T>
where
    K: Clone,
    T: Stream,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, T> StreamMap<K, T>
where
    K: Clone,
    T: Stream,
{
    /// Creates an empty [`StreamMap`]
    pub fn new() -> Self {
        Self {
            list: SelectAll::new(),
            terminate_on_empty: false,
            closed: false,
            waker: None,
        }
    }

    /// Closes the map to new streams while allowing existing streams to finish.
    pub fn close(&mut self) {
        self.closed = true;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    /// Returns whether [`Self::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Sets whether the map terminates when it becomes empty.
    pub fn set_terminate_on_empty(&mut self, terminate: bool) {
        self.terminate_on_empty = terminate;
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl<K, T> StreamMap<K, T>
where
    K: Clone + PartialEq,
    T: Stream,
{
    /// Inserts a stream if the map is open and the key is absent.
    ///
    /// Returns `false` and drops the stream if the map is closed or the key is present.
    pub fn insert(&mut self, key: K, stream: T) -> bool {
        self.try_insert(key, stream).is_ok()
    }

    /// Inserts a stream if the map is open and the key is absent.
    ///
    /// Returns the supplied key and stream if the map is closed or the key is present.
    pub fn try_insert(&mut self, key: K, stream: T) -> Result<(), (K, T)> {
        if self.closed || self.contains_key(&key) {
            return Err((key, stream));
        }

        self.insert_vacant(key, stream);
        Ok(())
    }

    /// Inserts a stream made by the closure if the map is open and the key is absent.
    ///
    /// The closure is skipped if the map is closed or the key is present.
    pub fn insert_with<F>(&mut self, key: K, make_stream: F) -> bool
    where
        F: FnOnce() -> T,
    {
        if self.closed || self.contains_key(&key) {
            return false;
        }

        self.insert_vacant(key, make_stream());
        true
    }

    fn insert_vacant(&mut self, key: K, stream: T) {
        let st = Box::pin(InnerMap::new(key, stream));
        self.list.push(st);

        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    /// Mark stream with assigned key to wake up on successful yield.
    /// Will return false if stream does not exist or if value is the same as
    /// previously set.
    pub fn set_wake_on_success(&mut self, key: &K, wake_on_success: bool) -> bool {
        self.list
            .iter_mut()
            .find(|st| st.matches_key(key))
            .is_some_and(|st| st.as_mut().set_wake_on_success_pin(wake_on_success))
    }

    /// An iterator visiting all key-value pairs in arbitrary order.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &T)> {
        self.list
            .iter()
            .filter_map(|st| st.as_ref().key_value_pin_ref())
            .map(|(key, stream)| (key, stream.get_ref()))
    }

    /// An iterator visiting all key-value pairs with a pinned valued in arbitrary order
    pub fn iter_pin(&mut self) -> impl Iterator<Item = (&K, Pin<&mut T>)> {
        self.list
            .iter_mut()
            .filter_map(|st| st.as_mut().key_value_pin())
    }

    /// Returns an iterator visiting all keys in arbitrary order.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.list
            .iter()
            .filter_map(|st| st.as_ref().key_value_pin_ref().map(|(key, _)| key))
    }

    /// An iterator visiting all values in arbitrary order.
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.list
            .iter()
            .filter_map(|st| st.as_ref().inner_pin_ref())
            .map(Pin::get_ref)
    }

    /// Returns `true` if the map contains a stream for the specified key.
    pub fn contains_key(&self, key: &K) -> bool {
        self.list
            .iter()
            .filter(|st| st.as_ref().inner_pin_ref().is_some())
            .any(|st| st.as_ref().key_pin().eq(key))
    }

    /// Clears the map.
    pub fn clear(&mut self) {
        self.list.clear();
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }

    /// Cancels the stream for the key by dropping it in place.
    pub fn cancel(&mut self, key: &K) -> bool {
        let cancelled = self
            .list
            .iter_mut()
            .find(|st| st.matches_key(key))
            .is_some_and(|st| st.as_mut().cancel());

        if cancelled {
            if let Some(waker) = self.waker.take() {
                waker.wake();
            }
        }
        cancelled
    }

    /// Returns a reference to the stream corresponding to the key.
    pub fn get(&self, key: &K) -> Option<&T> {
        self.list
            .iter()
            .find(|st| st.matches_key(key))
            .and_then(|st| st.as_ref().inner_pin_ref())
            .map(Pin::get_ref)
    }

    /// Returns a pinned stream corresponding to the key.
    pub fn get_pinned(&mut self, key: &K) -> Option<Pin<&mut T>> {
        self.list
            .iter_mut()
            .find(|st| st.matches_key(key))
            .and_then(|st| st.as_mut().inner_pin())
    }

    /// Returns the number of streams in the map.
    pub fn len(&self) -> usize {
        self.list
            .iter()
            .filter(|st| st.as_ref().inner_pin_ref().is_some())
            .count()
    }

    /// Return `true` map contains no elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Wakes all streams in the map.
    pub fn wake_all(&mut self) {
        for st in self.list.iter_mut() {
            st.as_mut().wake_pin();
        }
    }

    /// Wakes a specific stream by key.
    ///
    /// Note that this should be called if there is any direct changes to the stream
    /// via [`StreamMap::get_mut`] or similar that may require the waker to be notified.
    pub fn wake(&mut self, key: &K) {
        if let Some(entry) = self.list.iter_mut().find(|entry| entry.matches_key(key)) {
            entry.as_mut().wake_pin();
        }
    }
}

impl<K, T> StreamMap<K, T>
where
    K: Clone + PartialEq,
    T: Stream + Unpin,
{
    /// An iterator visiting all key-value pairs mutably in arbitrary order.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (&K, &mut T)> {
        self.iter_pin()
            .map(|(key, stream)| (key, Pin::get_mut(stream)))
    }

    /// An iterator visiting all values mutably in arbitrary order.
    pub fn values_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.iter_pin().map(|(_, stream)| Pin::get_mut(stream))
    }

    /// Returns a mutable stream corresponding to the key.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut T> {
        self.get_pinned(key).map(Pin::get_mut)
    }

    /// Returns a mutable stream or default value if it does not exist.
    ///
    /// # Panic
    /// 
    /// Will panic if the map is closed and the key is absent.
    pub fn get_mut_or_default(&mut self, key: &K) -> &mut T
    where
        K: Eq,
        T: Default,
    {
        if self.contains_key(key) {
            return self.get_mut(key).expect("valid entry");
        }
        assert!(!self.closed, "cannot insert into a closed map");
        self.insert(key.clone(), T::default());
        self.get_mut(key).expect("valid entry")
    }

    /// Removes a key from the map, returning the stream.
    pub fn remove(&mut self, key: &K) -> Option<T> {
        self.list
            .iter_mut()
            .find(|st| st.matches_key(key))
            .and_then(|st| st.as_mut().take_inner_pin())
    }
}

impl<K, T> FromIterator<(K, T)> for StreamMap<K, T>
where
    K: Clone + PartialEq,
    T: Stream,
{
    fn from_iter<I: IntoIterator<Item = (K, T)>>(iter: I) -> Self {
        let mut maps = Self::new();
        for (key, val) in iter {
            maps.insert(key, val);
        }
        maps
    }
}

impl<K, T> Stream for StreamMap<K, T>
where
    K: Clone,
    T: Stream,
{
    type Item = (K, T::Item);

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            match self.list.poll_next_unpin(cx) {
                Poll::Ready(Some((key, Some(item)))) => {
                    return Poll::Ready(Some((key, item)));
                }
                Poll::Ready(Some((_key, None))) => continue,
                Poll::Ready(None) if self.closed || self.terminate_on_empty => {
                    self.waker.take();
                    return Poll::Ready(None);
                }
                Poll::Ready(None) | Poll::Pending => {
                    self.waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.list.size_hint()
    }
}

impl<K, T> FusedStream for StreamMap<K, T>
where
    K: Clone,
    T: Stream,
{
    fn is_terminated(&self) -> bool {
        (self.closed || self.terminate_on_empty) && self.list.is_empty()
    }
}

#[cfg(test)]
mod test {
    use crate::stream::StreamMap;
    use core::pin::Pin;
    use core::task::{Context, Poll};
    use futures::stream::empty;
    use futures::{Stream, StreamExt};

    struct Once<T> {
        value: T,
    }

    impl<T> Once<T> {
        pub fn new(value: T) -> Self {
            Self { value }
        }

        pub fn get(&self) -> &T {
            &self.value
        }

        pub fn set(&mut self, val: T) {
            self.value = val;
        }
    }

    impl<T> Stream for Once<T>
    where
        T: Unpin,
    {
        type Item = T;
        fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    #[test]
    fn existing_key() {
        let mut map = StreamMap::new();
        assert!(map.insert(1, empty::<()>()));
        assert!(!map.insert(1, empty::<()>()));
    }

    #[test]
    fn supports_unboxed_async_stream() {
        let mut map = StreamMap::new();
        let stream = futures::stream::unfold(0, |value| async move {
            (value < 3).then_some((value, value + 1))
        });
        assert!(map.insert("numbers", stream));
        map.close();

        futures::executor::block_on(async move {
            assert_eq!(map.next().await, Some(("numbers", 0)));
            assert_eq!(map.next().await, Some(("numbers", 1)));
            assert_eq!(map.next().await, Some(("numbers", 2)));
            assert_eq!(map.next().await, None);
        });
    }

    #[test]
    fn poll_multiple_keyed_streams() {
        let mut map = StreamMap::new();
        map.insert(1, futures::stream::once(async { 10 }).boxed());
        map.insert(2, futures::stream::once(async { 20 }).boxed());

        map.insert(3, futures::stream::iter(alloc::vec![30, 40, 50]).boxed());

        futures::executor::block_on(async move {
            assert_eq!(map.next().await, Some((1, 10)));
            assert_eq!(map.next().await, Some((2, 20)));
            assert_eq!(map.next().await, Some((3, 30)));
            assert_eq!(map.next().await, Some((3, 40)));
            assert_eq!(map.next().await, Some((3, 50)));
            let pending =
                futures::future::poll_fn(|cx| Poll::Ready(map.poll_next_unpin(cx).is_pending()))
                    .await;
            assert!(pending);
            map.close();
            assert_eq!(map.next().await, None);
        })
    }

    #[test]
    fn get_from_map() {
        let mut map = StreamMap::new();
        map.insert(1, Once::new(10));
        map.insert(2, Once::new(20));

        {
            let value0 = map.get(&1).expect("valid entry").get();
            let value1 = map.get(&2).expect("valid entry").get();

            assert_eq!(value0, &10);
            assert_eq!(value1, &20);
        }

        {
            map.get_mut(&1).expect("valid entry").set(100);
            let value0 = map.get(&1).expect("valid entry").get();
            assert_eq!(*value0, 100);
        }
    }
}
