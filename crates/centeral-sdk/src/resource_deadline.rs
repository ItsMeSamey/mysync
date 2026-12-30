//! Original local typed FD deadline shared by desktop and installed mobile provider.
use std::{io,time::{Duration,Instant}};
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum RetainedResourceRole{ControlPortable,FolderHost,ReviewedBrowse}
impl RetainedResourceRole{
    fn frame_limit(self)->Duration{
        match self{Self::ControlPortable=>Duration::from_secs(40),Self::FolderHost|Self::ReviewedBrowse=>Duration::from_secs(15)}
    }
}
#[derive(Debug)]
pub enum ConnectionDeadline{
    Finite(Instant),
    Retained{role:RetainedResourceRole,frame:Option<Instant>},
}
pub fn closed()->io::Error{io::Error::new(io::ErrorKind::BrokenPipe,"Original resource exchange closed")}
impl ConnectionDeadline{
    pub fn current(&self)->Option<Instant>{
        match self{Self::Finite(at)=>Some(*at),Self::Retained{frame,..}=>*frame}
    }
    pub fn check(&self,now:Instant)->io::Result<()>{
        if self.current().is_some_and(|at|now>=at){Err(closed())}else{Ok(())}
    }
    pub fn begin(&mut self,role:RetainedResourceRole,now:Instant)->io::Result<()>{
        self.check(now)?;
        if !matches!(self,Self::Finite(_)){return Err(closed());}
        *self=Self::Retained{role,frame:None};Ok(())
    }
    pub fn set_frame(&mut self,requested:Option<Instant>,now:Instant)->io::Result<()>{
        self.check(now)?;
        if let Self::Finite(at)=self{
            let Some(requested)=requested else{return Err(closed());};
            if requested<=now{return Err(closed());}
            *at=(*at).min(requested);
            return Ok(());
        }
        let Self::Retained{role,frame}=self else{unreachable!()};
        match requested{
            None=>*frame=None,
            Some(requested)=>{
                if requested<=now{return Err(closed());}
                let bounded=requested.min(now+role.frame_limit());
                *frame=Some(frame.map_or(bounded,|old|old.min(bounded)));
            }
        }
        Ok(())
    }
    pub fn arm_if_idle(&mut self,now:Instant)->io::Result<()>{
        self.check(now)?;
        if let Self::Retained{role,frame}=self{
            if frame.is_none(){*frame=Some(now+role.frame_limit());}
        }
        Ok(())
    }
}
