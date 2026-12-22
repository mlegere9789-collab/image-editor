//! Parallelism shim. With the `parallel` feature this is just rayon's prelude. Without it
//! (the WebAssembly build) the same method names resolve to plain sequential iterators, so
//! layer code is written once and runs in both places.

#[cfg(feature = "parallel")]
pub use rayon::prelude::*;

#[cfg(not(feature = "parallel"))]
pub use serial::*;

#[cfg(not(feature = "parallel"))]
mod serial {
    pub trait ParSlice<T> {
        fn par_chunks(&self, n: usize) -> std::slice::Chunks<'_, T>;
        fn par_iter(&self) -> std::slice::Iter<'_, T>;
    }
    impl<T> ParSlice<T> for [T] {
        fn par_chunks(&self, n: usize) -> std::slice::Chunks<'_, T> {
            self.chunks(n)
        }
        fn par_iter(&self) -> std::slice::Iter<'_, T> {
            self.iter()
        }
    }
    pub trait ParSliceMut<T> {
        fn par_chunks_mut(&mut self, n: usize) -> std::slice::ChunksMut<'_, T>;
        fn par_iter_mut(&mut self) -> std::slice::IterMut<'_, T>;
    }
    impl<T> ParSliceMut<T> for [T] {
        fn par_chunks_mut(&mut self, n: usize) -> std::slice::ChunksMut<'_, T> {
            self.chunks_mut(n)
        }
        fn par_iter_mut(&mut self) -> std::slice::IterMut<'_, T> {
            self.iter_mut()
        }
    }
    pub trait IntoParIter {
        type Iter;
        fn into_par_iter(self) -> Self::Iter;
    }
    impl IntoParIter for std::ops::Range<usize> {
        type Iter = std::ops::Range<usize>;
        fn into_par_iter(self) -> Self::Iter {
            self
        }
    }
}
