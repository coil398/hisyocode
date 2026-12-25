//! くり返し読み直す値。一度の失敗では、前に読めた値を捨てない。

#[derive(Clone, Debug)]
pub(crate) struct Latest<T> {
    pub(crate) data: Option<T>,
    /// 最後の読み取りの失敗。成功すると消える。
    pub(crate) error: Option<String>,
}

impl<T> Default for Latest<T> {
    fn default() -> Self {
        Self { data: None, error: None }
    }
}

impl<T: PartialEq> Latest<T> {
    /// 読み取った結果を入れる。表示が変わるときだけ true を返す。
    pub(crate) fn accept(&mut self, result: Result<T, String>) -> bool {
        match result {
            Ok(data) => {
                let recovered = self.error.take().is_some();
                if self.data.as_ref() == Some(&data) {
                    return recovered;
                }
                self.data = Some(data);
                true
            }
            Err(error) => {
                if self.error.as_ref() == Some(&error) {
                    return false;
                }
                self.error = Some(error);
                true
            }
        }
    }
}

impl<T> Latest<T> {
    /// 成功も失敗もまだ一度もない。
    pub(crate) fn unread(&self) -> bool {
        self.data.is_none() && self.error.is_none()
    }
}
