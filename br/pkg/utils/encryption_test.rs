// Copyright 2026 AsterSQL.
// Copyright 2026 PingCAP, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use crate::encryption::Decrypt;
use crate::kvproto::{brpb::CipherInfo, encryptionpb::EncryptionMethod};
use astersql_br_pkg_errors::ErrInvalidArgument;
use astersql_errors::{ErrorEqual, SharedError};
use astersql_util_encrypt::AESEncryptWithCTR;

#[test]
fn TestDecryptIVLength() {
    let invalid_argument = SharedError::new((*ErrInvalidArgument).clone());
    for (method, key_len) in [
        (EncryptionMethod::Aes128Ctr, 16),
        (EncryptionMethod::Aes192Ctr, 24),
        (EncryptionMethod::Aes256Ctr, 32),
    ] {
        let mut cipher = CipherInfo::new();
        cipher.set_cipher_type(method);
        cipher.set_cipher_key(vec![0; key_len]);
        let iv = [0; 16];
        let ciphertext = AESEncryptWithCTR(b"data", cipher.get_cipher_key(), &iv).unwrap();
        assert_eq!(
            Decrypt(ciphertext.clone(), Some(&cipher), &iv).unwrap(),
            b"data",
            "{method:?}"
        );

        for size in [0, 12, 15, 17] {
            let err = Decrypt(ciphertext.clone(), Some(&cipher), &vec![0; size]).unwrap_err();
            assert!(
                ErrorEqual(Some(&err), Some(&invalid_argument)),
                "{method:?}, IV size {size}: {err}"
            );
            assert!(
                err.to_string()
                    .contains(&format!("invalid IV length: expected 16, got {size}")),
                "{method:?}, IV size {size}: {err}"
            );
        }
    }

    let mut plaintext_cipher = CipherInfo::new();
    plaintext_cipher.set_cipher_type(EncryptionMethod::Plaintext);
    for cipher in [None, Some(&plaintext_cipher)] {
        assert_eq!(Decrypt(b"data".to_vec(), cipher, &[]).unwrap(), b"data");
    }
}
