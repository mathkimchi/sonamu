use crate::nodular_applet::{AppletContext, NodularAppletInitializer, StandardApplet};

/// An applet made from `Args`
pub trait CreatableNodularApplet<Args>: StandardApplet + Sized
where
    // it is boxed as a `dyn StandardApplet`
    Self: 'static,
    // the applet is made on its own thread
    Args: Send + 'static,
{
    fn new(args: Args, hook: AppletContext) -> Self;

    fn get_boxed_initiator(args: Args) -> NodularAppletInitializer {
        NodularAppletInitializer::new(|hook: AppletContext| Box::new(Self::new(args, hook)))
    }
}
