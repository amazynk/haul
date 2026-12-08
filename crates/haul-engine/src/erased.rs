use std::{fmt, pin::Pin, sync::Arc};

use bytes::Bytes;
use haul_types::{ByteRange, Checksum};

use crate::source::{Body, Connection, Probe, SendSource, Source, SourceError, Span, Validator};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Object-safe form of [`Source`], so sources of different protocols can be mixed.
trait ErasedSource: Send + Sync {
    fn probe(&self) -> BoxFuture<'_, Result<(Probe, DynConn), SourceError>>;
    fn connect(&self) -> BoxFuture<'_, Result<DynConn, SourceError>>;
    fn checksum(&self) -> Option<Checksum>;
    fn reject(&self, range: ByteRange);
}

trait ErasedConn: Send {
    fn fetch<'a>(
        &'a mut self,
        span: Span,
        validator: Option<&'a Validator>,
    ) -> BoxFuture<'a, Result<DynBody, SourceError>>;
    fn protocol(&self) -> Option<&'static str>;
}

trait ErasedBody: Send {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SourceError>>;
}

impl<S: SendSource> ErasedSource for S {
    fn probe(&self) -> BoxFuture<'_, Result<(Probe, DynConn), SourceError>> {
        Box::pin(async move { Source::probe(self).await.map(|(p, c)| (p, DynConn(Box::new(c)))) })
    }

    fn connect(&self) -> BoxFuture<'_, Result<DynConn, SourceError>> {
        Box::pin(async move { Source::connect(self).await.map(|c| DynConn(Box::new(c))) })
    }

    fn checksum(&self) -> Option<Checksum> {
        Source::checksum(self)
    }

    fn reject(&self, range: ByteRange) {
        Source::reject(self, range);
    }
}

impl<C: crate::SendConn> ErasedConn for C {
    fn fetch<'a>(
        &'a mut self,
        span: Span,
        validator: Option<&'a Validator>,
    ) -> BoxFuture<'a, Result<DynBody, SourceError>> {
        Box::pin(async move { Connection::fetch(self, span, validator).await.map(|b| DynBody(Box::new(b))) })
    }

    fn protocol(&self) -> Option<&'static str> {
        Connection::protocol(self)
    }
}

impl<B: Body<chunk(..): Send>> ErasedBody for B {
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, SourceError>> {
        Box::pin(Body::chunk(self))
    }
}

/// Any source behind one type; costs a boxed future per call.
#[derive(Clone)]
pub struct DynSource(Arc<dyn ErasedSource>);

impl DynSource {
    pub fn new<S: SendSource>(source: S) -> Self {
        Self(Arc::new(source))
    }

    pub fn from_arc<S: SendSource>(source: Arc<S>) -> Self {
        Self(source)
    }
}

impl fmt::Debug for DynSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DynSource")
    }
}

pub struct DynConn(Box<dyn ErasedConn>);

impl fmt::Debug for DynConn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("DynConn").field(&self.0.protocol()).finish()
    }
}

pub struct DynBody(Box<dyn ErasedBody>);

impl fmt::Debug for DynBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DynBody")
    }
}

impl Source for DynSource {
    type Conn = DynConn;

    async fn probe(&self) -> Result<(Probe, DynConn), SourceError> {
        self.0.probe().await
    }

    async fn connect(&self) -> Result<DynConn, SourceError> {
        self.0.connect().await
    }

    fn checksum(&self) -> Option<Checksum> {
        self.0.checksum()
    }

    fn reject(&self, range: ByteRange) {
        self.0.reject(range);
    }
}

impl Connection for DynConn {
    type Body = DynBody;

    async fn fetch(&mut self, span: Span, validator: Option<&Validator>) -> Result<DynBody, SourceError> {
        self.0.fetch(span, validator).await
    }

    fn protocol(&self) -> Option<&'static str> {
        self.0.protocol()
    }
}

impl Body for DynBody {
    async fn chunk(&mut self) -> Result<Option<Bytes>, SourceError> {
        self.0.chunk().await
    }
}
