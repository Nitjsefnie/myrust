use crate::myisamdef::*;
use handler::*;

impl MyisamShare {
    pub fn ft_cmp(&self, _: usize, _: &Record, _: &Record) -> bool {
        todo!()
    }
}
impl MiInfo {
    pub fn ft_add(&mut self, _: &MyisamShare, _: usize, _: &mut [u8], _: &Record, _: u64) -> HaResult<()> {
        todo!()
    }
    pub fn ft_del(&mut self, _: &MyisamShare, _: usize, _: &mut [u8], _: &Record, _: u64) -> HaResult<()> {
        todo!()
    }
    pub fn ft_update(
        &mut self,
        _: &MyisamShare,
        _: usize,
        _: &mut [u8],
        _: &Record,
        _: &Record,
        _: u64,
    ) -> HaResult<()> {
        todo!()
    }
    pub fn ft_convert_to_ft2(&mut self, _: &MyisamShare, _: usize, _: &mut [u8], _: Vec<u8>) -> HaResult<()> {
        todo!()
    }
}
